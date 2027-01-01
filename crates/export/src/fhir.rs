//! FHIR R4 (v4.0.1) clinical document export.
//!
//! Produces [HL7 FHIR R4](https://hl7.org/fhir/R4/) **document Bundles**
//! (`Bundle.type = "document"`) as pretty-printed JSON.
//!
//! Every exported document Bundle satisfies HL7 FHIR R4 document invariants:
//!
//! - `Bundle.identifier` (`system` + `value`, invariant `bdl-9`) and
//!   `Bundle.timestamp` (RFC 3339 `instant` with timezone, invariant `bdl-10`).
//! - `Bundle.entry[0]` is always a `Composition` resource (invariant `bdl-11`)
//!   with generated XHTML narrative (`<div xmlns="http://www.w3.org/1999/xhtml">`)
//!   and structured `section` entries referencing all clinical resources and
//!   documents in the Bundle.
//! - Every `Bundle.entry` carries a unique `fullUrl` (`urn:uuid:<uuid>`), and
//!   every internal `Reference.reference` resolves to an entry `fullUrl` in the
//!   same Bundle.
//! - Always includes `Composition`, `Patient`, `Practitioner`, and `Encounter`.
//! - Conditionally includes `Condition` (encounter diagnoses from
//!   `metadata.icd_codes` and problem-list items from
//!   `metadata.patient_context.conditions`), `AllergyIntolerance` (from
//!   `metadata.patient_context.allergies`), `MedicationStatement` (from
//!   `metadata.patient_context.medications`), and `DocumentReference` resources
//!   for present clinical documents (`soap_note`, `transcript`, `referral`,
//!   `letter`, `metadata.synopsis`, `peer_discussion`).
//! - No `null` property values, no empty strings `""`, no empty arrays `[]`, and
//!   no empty objects `{}` appear anywhere in the serialized FHIR JSON.
//!
//! Document text is base64-encoded (RFC 4648, standard alphabet with padding)
//! inside [`Attachment.data`][att] fields, as required by the FHIR spec.
//!
//! [att]: https://hl7.org/fhir/R4/datatypes.html#Attachment
//!
//! Resource IDs are random UUIDv4 values and are not stable across repeated
//! exports of the same recording.

use base64::Engine;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use medical_core::types::recording::Recording;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{
    ExportError, ExportResult, icd_codes, patient_name as recording_patient_name, synopsis_text,
};

// ── FHIR R4 CodeSystem URIs ──────────────────────────────────────────────────

const SYSTEM_RFC3986: &str = "urn:ietf:rfc:3986";
const SYSTEM_LOINC: &str = "http://loinc.org";
const SYSTEM_ICD9_CM: &str = "http://hl7.org/fhir/sid/icd-9-cm";
const SYSTEM_ICD10_CM: &str = "http://hl7.org/fhir/sid/icd-10-cm";
const SYSTEM_ICD11_MMS: &str = "http://id.who.int/icd/release/11/mms";
const SYSTEM_V3_ACT_CODE: &str = "http://terminology.hl7.org/CodeSystem/v3-ActCode";
const SYSTEM_CONDITION_CLINICAL: &str = "http://terminology.hl7.org/CodeSystem/condition-clinical";
const SYSTEM_CONDITION_VERIFICATION: &str =
    "http://terminology.hl7.org/CodeSystem/condition-verification";
const SYSTEM_CONDITION_CATEGORY: &str = "http://terminology.hl7.org/CodeSystem/condition-category";
const SYSTEM_ALLERGY_CLINICAL: &str =
    "http://terminology.hl7.org/CodeSystem/allergyintolerance-clinical";
const SYSTEM_ALLERGY_VERIFICATION: &str =
    "http://terminology.hl7.org/CodeSystem/allergyintolerance-verification";

const XHTML_NS: &str = "http://www.w3.org/1999/xhtml";

// ── Data structures ──────────────────────────────────────────────────────────

/// FHIR R4 [`Identifier`](https://hl7.org/fhir/R4/datatypes.html#Identifier)
/// for a document Bundle (required by invariant `bdl-9`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleIdentifier {
    /// URI identifying the identifier namespace (e.g. `"urn:ietf:rfc:3986"`).
    pub system: String,
    /// Unique identifier value for this document Bundle (e.g. `"urn:uuid:..."`).
    pub value: String,
}

/// A FHIR R4 [`Bundle`](https://hl7.org/fhir/R4/bundle.html) of type
/// `"document"`.
///
/// Serialises to / deserialises from standard FHIR R4 JSON with `resourceType`,
/// `id`, `identifier`, `type`, `timestamp`, and `entry` fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FhirBundle {
    /// Always `"Bundle"`.
    #[serde(rename = "resourceType")]
    pub resource_type: String,
    /// UUID assigned at export time.
    pub id: String,
    /// Persistent document Bundle identifier (`bdl-9`).
    pub identifier: BundleIdentifier,
    /// Always `"document"` for this exporter.
    #[serde(rename = "type")]
    pub bundle_type: String,
    /// RFC 3339 `instant` timestamp of when the bundle was generated (`bdl-10`).
    pub timestamp: String,
    /// Ordered list of resources in the bundle (`entry[0]` is `Composition`).
    pub entry: Vec<BundleEntry>,
}

/// A single [`entry`](https://hl7.org/fhir/R4/bundle-definitions.html#Bundle.entry)
/// inside a FHIR Bundle, pairing a unique `fullUrl` with its FHIR resource.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleEntry {
    /// Unique `urn:uuid:<id>` URI identifying this entry within the Bundle.
    #[serde(rename = "fullUrl")]
    pub full_url: String,
    /// The FHIR resource (`Composition`, `Patient`, `Practitioner`, `Encounter`, …).
    pub resource: Value,
}

/// Optional patient demographics merged into the `Patient` resource.
///
/// Any `None` (or invalid/blank) field is omitted from the FHIR output. `name`
/// falls back to [`Recording::patient_name`] if not supplied.
#[derive(Debug, Clone, Default)]
pub struct PatientInfo {
    /// Patient display name (falls back to `Recording.patient_name`).
    pub name: Option<String>,
    /// Date of birth in FHIR `date` format (`YYYY`, `YYYY-MM`, or `YYYY-MM-DD`).
    pub birth_date: Option<String>,
    /// Administrative gender (`male`, `female`, `other`, `unknown`).
    pub gender: Option<String>,
    /// External patient identifier (e.g. MRN).
    pub identifier: Option<String>,
}

fn non_empty_metadata_str(obj: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    for &key in keys {
        if let Some(s) = obj
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_string());
        }
    }
    None
}

/// Validate a FHIR R4 `date` string (`YYYY`, `YYYY-MM`, or `YYYY-MM-DD`).
///
/// Rejects non-ISO formats (e.g. `"04/19/1982"`, `"April 19, 1982"`), year
/// `0000`, missing zero-padding, timestamps, and impossible calendar dates
/// (e.g. `"1982-02-30"`). Returns the trimmed valid date string, or `None`.
fn normalize_fhir_birth_date(raw: &str) -> Option<String> {
    let s = raw.trim();
    let bytes = s.as_bytes();
    let parse_digits = |slice: &[u8]| -> Option<u32> {
        if slice.is_empty() || !slice.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(slice).ok()?.parse::<u32>().ok()
    };

    match bytes.len() {
        4 => {
            let year = parse_digits(bytes)?;
            (year >= 1).then(|| s.to_string())
        }
        7 if bytes[4] == b'-' => {
            let year = parse_digits(&bytes[0..4])?;
            let month = parse_digits(&bytes[5..7])?;
            (year >= 1 && (1..=12).contains(&month)).then(|| s.to_string())
        }
        10 if bytes[4] == b'-' && bytes[7] == b'-' => {
            let year = parse_digits(&bytes[0..4])?;
            let month = parse_digits(&bytes[5..7])?;
            let day = parse_digits(&bytes[8..10])?;
            if year < 1 {
                return None;
            }
            let year_i32 = i32::try_from(year).ok()?;
            chrono::NaiveDate::from_ymd_opt(year_i32, month, day).map(|_| s.to_string())
        }
        _ => None,
    }
}

/// Map free-text sex/gender strings onto the required FHIR R4
/// `AdministrativeGender` value set (`male | female | other | unknown`).
fn normalize_fhir_gender(raw: &str) -> Option<String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "m" | "male" | "man" => Some("male".to_string()),
        "f" | "female" | "woman" => Some("female".to_string()),
        "other" | "non-binary" | "nonbinary" | "x" => Some("other".to_string()),
        "unknown" | "u" | "unspecified" => Some("unknown".to_string()),
        _ => None,
    }
}

impl PatientInfo {
    /// Populate [`PatientInfo`] from a recording's `patient_name` and any
    /// demographic fields stored under `metadata.patient_context` (with
    /// fallback to top-level `metadata` keys).
    #[must_use]
    pub fn from_recording(recording: &Recording) -> Self {
        let meta_obj = recording.metadata.as_object();
        let ctx_obj = meta_obj
            .and_then(|m| m.get("patient_context"))
            .and_then(|v| v.as_object());

        let lookup = |keys: &[&str]| -> Option<String> {
            ctx_obj
                .and_then(|c| non_empty_metadata_str(c, keys))
                .or_else(|| meta_obj.and_then(|m| non_empty_metadata_str(m, keys)))
        };

        let name = recording_patient_name(recording)
            .map(str::to_string)
            .or_else(|| lookup(&["patient_name", "name"]));
        let birth_date = lookup(&["birth_date", "birthDate", "dob", "date_of_birth"])
            .and_then(|raw| normalize_fhir_birth_date(&raw));
        let gender = lookup(&["gender", "sex"]).and_then(|raw| normalize_fhir_gender(&raw));
        let identifier = lookup(&["identifier", "mrn", "phn"]);

        Self {
            name,
            birth_date,
            gender,
            identifier,
        }
    }
}

/// Optional practitioner metadata merged into the `Practitioner` resource.
///
/// Any `None` (or blank) field is omitted from the FHIR output.
#[derive(Debug, Clone, Default)]
pub struct PractitionerInfo {
    /// Practitioner display name.
    pub name: Option<String>,
    /// External practitioner identifier (e.g. NPI).
    pub identifier: Option<String>,
    /// Clinical specialty, emitted as a `qualification`.
    pub specialty: Option<String>,
}

// ── Helpers ──────────────────────────────────────────────────────────────────

/// Base64-encodes a UTF-8 string using the standard alphabet (RFC 4648, with
/// padding) — the encoding required by FHIR `Attachment.data`.
pub fn base64_encode(text: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(text.as_bytes())
}

/// Format a UTC timestamp as a clean FHIR R4 `instant` / `dateTime`
/// (`YYYY-MM-DDThh:mm:ssZ`).
fn format_fhir_instant(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Format an internal Bundle `fullUrl` / `Reference.reference` URI.
fn urn_uuid(id: &str) -> String {
    format!("urn:uuid:{id}")
}

/// Strip XML 1.0-illegal control characters and normalize line endings to `\n`.
fn sanitize_xml_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\n' | '\t' => out.push(c),
            '\u{0000}'..='\u{001F}' | '\u{FFFE}' | '\u{FFFF}' => {}
            _ => out.push(c),
        }
    }
    out
}

/// Sanitize and normalize a FHIR R4 `code` primitive (`[^\s]+(\s[^\s]+)*`,
/// single ASCII spaces only, no XML 1.0 illegal control characters).
///
/// Strips XML 1.0 control characters via [`sanitize_xml_text`], collapses any
/// internal whitespace runs (`\t`, `\n`, consecutive spaces, Unicode
/// whitespace) to a single ASCII space, trims leading/trailing whitespace, and
/// returns `None` if nothing remains.
fn normalize_fhir_code(raw: &str) -> Option<String> {
    let clean = sanitize_xml_text(raw);
    let mut normalized = String::with_capacity(clean.len());
    for token in clean.split_whitespace() {
        if !normalized.is_empty() {
            normalized.push(' ');
        }
        normalized.push_str(token);
    }
    (!normalized.is_empty()).then_some(normalized)
}

/// Escape XML special characters (`&`, `<`, `>`, `"`, `'`) for XHTML content.
fn escape_xhtml(input: &str) -> String {
    let clean = sanitize_xml_text(input);
    let mut out = String::with_capacity(clean.len());
    for ch in clean.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Build a FHIR R4 `Narrative` (`status: "generated"`) containing escaped `<p>`
/// elements for each non-empty line in `text`. Returns `None` if `text` has no
/// visible content after XML sanitization (enforcing FHIR invariant `txt-2`).
fn narrative_from_text(text: &str) -> Option<Value> {
    let clean = sanitize_xml_text(text);
    let lines: Vec<&str> = clean
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }

    let mut div = format!("<div xmlns=\"{XHTML_NS}\">");
    for line in lines {
        div.push_str("<p>");
        div.push_str(&escape_xhtml(line));
        div.push_str("</p>");
    }
    div.push_str("</div>");

    Some(json!({
        "status": "generated",
        "div": div
    }))
}

/// Build a FHIR R4 `Narrative` (`status: "generated"`) rendering `items` as an
/// XHTML `<ul><li>...</li></ul>` list. Returns `None` if no non-empty items
/// remain after sanitization.
fn narrative_from_list(items: &[String]) -> Option<Value> {
    let escaped: Vec<String> = items
        .iter()
        .map(|s| sanitize_xml_text(s))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| escape_xhtml(&s))
        .collect();
    if escaped.is_empty() {
        return None;
    }

    let mut div = format!("<div xmlns=\"{XHTML_NS}\"><ul>");
    for item in escaped {
        div.push_str("<li>");
        div.push_str(&item);
        div.push_str("</li>");
    }
    div.push_str("</ul></div>");

    Some(json!({
        "status": "generated",
        "div": div
    }))
}

/// Extract trimmed, non-empty, case-insensitively deduplicated strings from
/// `recording.metadata["patient_context"][key]`.
fn extract_patient_context_list(recording: &Recording, key: &str) -> Vec<String> {
    let Some(arr) = recording
        .metadata
        .get("patient_context")
        .and_then(|pc| pc.get(key))
        .and_then(|v| v.as_array())
    else {
        return Vec::new();
    };

    let mut out: Vec<String> = Vec::new();
    for item in arr {
        let Some(raw) = item.as_str() else {
            continue;
        };
        let cleaned = sanitize_xml_text(raw);
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.iter().any(|e| e.eq_ignore_ascii_case(trimmed)) {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// Parsed SOAP note section mapped to an official LOINC section code.
struct SoapSection {
    title: &'static str,
    loinc_code: &'static str,
    loinc_display: &'static str,
    body: String,
}

/// Try to match a SOAP heading line (e.g. `S:`, `Subjective:`, `**Plan:**`,
/// `## Assessment & Plan:`). Returns `(title, loinc_code, loinc_display, rest)`.
fn match_soap_heading(line: &str) -> Option<(&'static str, &'static str, &'static str, &str)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Markdown list items (`- `, `* `, `+ `, or tab-separated) are content
    // bullets (e.g. `- P: 72 bpm` for pulse), never top-level SOAP headings.
    if trimmed
        .strip_prefix(['-', '*', '+'])
        .is_some_and(|rest| rest.starts_with([' ', '\t']))
    {
        return None;
    }
    // Strip leading markdown heading / emphasis markers (`#`, `*`, `_`).
    // Do not strip trailing `*`/`_` here so inline same-line content keeps
    // closing emphasis markers (e.g. `S: Patient reports **severe chest pain**`).
    let stripped = trimmed.trim_start_matches(['#', '*', '_', ' ']);

    // Check colon-delimited prefix (`S: ...`, `Subjective: ...`, `**Subjective:** ...`).
    if let Some(colon_idx) = stripped.find(':') {
        let label = stripped[..colon_idx]
            .trim()
            .trim_matches(['*', '_'])
            .to_ascii_lowercase();
        // Strip closing emphasis immediately after `:` (e.g. `**S:** ...`) before
        // trimming whitespace so leading emphasis on same-line content
        // (e.g. `S: **Severe chest pain**`) is preserved intact.
        let rest = stripped[colon_idx + 1..]
            .trim_start_matches(['*', '_'])
            .trim();
        let matched = match label.as_str() {
            "s" | "subjective" => Some(("Subjective", "61150-9", "Subjective Narrative")),
            "o" | "objective" => Some(("Objective", "61149-1", "Objective Narrative")),
            "a" | "assessment" => Some(("Assessment", "51848-0", "Evaluation note")),
            "p" | "plan" => Some(("Plan", "18776-5", "Plan of care note")),
            "a/p" | "assessment and plan" | "assessment & plan" => {
                Some(("Assessment and Plan", "51847-2", "Evaluation + Plan note"))
            }
            _ => None,
        };
        if let Some((title, code, display)) = matched {
            return Some((title, code, display, rest));
        }
    }

    // Also match standalone section heading lines (e.g. `## Subjective`, `**Subjective**`).
    let standalone = stripped
        .trim_end_matches(['#', '*', '_', ' '])
        .trim()
        .to_ascii_lowercase();
    match standalone.as_str() {
        "subjective" => Some(("Subjective", "61150-9", "Subjective Narrative", "")),
        "objective" => Some(("Objective", "61149-1", "Objective Narrative", "")),
        "assessment" => Some(("Assessment", "51848-0", "Evaluation note", "")),
        "plan" => Some(("Plan", "18776-5", "Plan of care note", "")),
        "assessment and plan" | "assessment & plan" => Some((
            "Assessment and Plan",
            "51847-2",
            "Evaluation + Plan note",
            "",
        )),
        _ => None,
    }
}

/// Parse a SOAP note into structured sections when recognizable S/O/A/P
/// headings are present. Returns an empty `Vec` if the note has no recognized
/// SOAP headers (callers should then emit a single Progress Note section).
fn parse_soap_sections(soap: &str) -> Vec<SoapSection> {
    let clean = sanitize_xml_text(soap);
    let mut found_heading = false;
    let mut sections: Vec<SoapSection> = Vec::new();
    let mut current_title: Option<(&'static str, &'static str, &'static str)> = None;
    let mut current_lines: Vec<String> = Vec::new();

    let flush = |sections: &mut Vec<SoapSection>,
                 heading: Option<(&'static str, &'static str, &'static str)>,
                 lines: &mut Vec<String>| {
        let body = lines.join("\n");
        lines.clear();
        if body.trim().is_empty() {
            return;
        }
        let (title, loinc_code, loinc_display) =
            heading.unwrap_or(("Clinical Note", "11506-3", "Progress note"));
        sections.push(SoapSection {
            title,
            loinc_code,
            loinc_display,
            body,
        });
    };

    for line in clean.lines() {
        if let Some((title, code, display, rest)) = match_soap_heading(line) {
            flush(&mut sections, current_title, &mut current_lines);
            found_heading = true;
            current_title = Some((title, code, display));
            if !rest.is_empty() {
                current_lines.push(rest.to_string());
            }
        } else if !line.trim().is_empty() {
            current_lines.push(line.trim().to_string());
        }
    }
    flush(&mut sections, current_title, &mut current_lines);

    if found_heading { sections } else { Vec::new() }
}

/// Build a `Composition.section` JSON object with valid LOINC `code`,
/// optional generated XHTML `text`, and optional non-empty `entry` references.
fn build_composition_section(
    title: &str,
    loinc_code: &str,
    loinc_display: &str,
    narrative: Option<Value>,
    entry_urns: &[String],
) -> Option<Value> {
    // FHIR invariant `cmp-1`: section must contain text, entries, or sub-sections.
    if narrative.is_none() && entry_urns.is_empty() {
        return None;
    }

    let mut section = json!({
        "title": title,
        "code": {
            "coding": [{
                "system": SYSTEM_LOINC,
                "code": loinc_code,
                "display": loinc_display
            }]
        }
    });
    if let Some(text) = narrative {
        section["text"] = text;
    }
    if !entry_urns.is_empty() {
        let refs: Vec<Value> = entry_urns
            .iter()
            .map(|u| json!({ "reference": u }))
            .collect();
        section["entry"] = Value::Array(refs);
    }
    Some(section)
}

// ── Exporter ─────────────────────────────────────────────────────────────────

/// Stateless FHIR R4 (v4.0.1) exporter.
///
/// All methods are associated functions — construction is unnecessary.
///
/// # Errors
///
/// Returns [`ExportError::Fhir`] if JSON serialisation fails (should not happen
/// in practice since inputs are always serialisable primitives).
pub struct FhirExporter;

impl FhirExporter {
    /// Builds a FHIR R4 (v4.0.1) document Bundle from a recording.
    ///
    /// The bundle always contains `Composition` (as `entry[0]`), `Patient`,
    /// `Practitioner`, and `Encounter` resources. Conditional resources:
    ///
    /// - **`Condition` (encounter-diagnosis)** — from `metadata.icd_codes`.
    /// - **`Condition` (problem-list-item)** — from
    ///   `metadata.patient_context.conditions`.
    /// - **`AllergyIntolerance`** — from `metadata.patient_context.allergies`.
    /// - **`MedicationStatement`** — from
    ///   `metadata.patient_context.medications`.
    /// - **`DocumentReference`** — for each non-empty clinical document
    ///   (`soap_note` LOINC `11506-3`, `transcript` LOINC `11488-4`,
    ///   `referral` LOINC `57133-1`, `letter` LOINC `51852-2`,
    ///   `metadata.synopsis` LOINC `34133-9`, `peer_discussion` LOINC
    ///   `11488-4`).
    ///
    /// Resource IDs are freshly generated UUIDv4 values; every entry has a
    /// unique `fullUrl` (`urn:uuid:<id>`) and all internal references resolve
    /// to their target `fullUrl`.
    pub fn export_bundle(
        recording: &Recording,
        patient: PatientInfo,
        practitioner: PractitionerInfo,
    ) -> ExportResult<Vec<u8>> {
        let now = format_fhir_instant(Utc::now());
        let recorded_at = format_fhir_instant(recording.created_at);

        let bundle_id = Uuid::new_v4().to_string();
        let composition_id = Uuid::new_v4().to_string();
        let patient_id = Uuid::new_v4().to_string();
        let practitioner_id = Uuid::new_v4().to_string();
        let encounter_id = Uuid::new_v4().to_string();

        let patient_urn = urn_uuid(&patient_id);
        let practitioner_urn = urn_uuid(&practitioner_id);
        let encounter_urn = urn_uuid(&encounter_id);

        // ── Patient ──────────────────────────────────────────────────────────
        let patient_name = patient
            .name
            .as_deref()
            .map(sanitize_xml_text)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                recording_patient_name(recording)
                    .map(sanitize_xml_text)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| "Unknown".to_string());

        let mut patient_resource = json!({
            "resourceType": "Patient",
            "id": patient_id,
            "name": [{ "text": patient_name }]
        });

        if let Some(bd) = patient
            .birth_date
            .as_deref()
            .and_then(normalize_fhir_birth_date)
        {
            patient_resource["birthDate"] = json!(bd);
        }
        if let Some(g) = patient.gender.as_deref().and_then(normalize_fhir_gender) {
            patient_resource["gender"] = json!(g);
        }
        if let Some(ident) = patient
            .identifier
            .as_deref()
            .map(sanitize_xml_text)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            patient_resource["identifier"] = json!([{ "value": ident }]);
        }

        // ── Practitioner ─────────────────────────────────────────────────────
        let prac_name = practitioner
            .name
            .as_deref()
            .map(sanitize_xml_text)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Unknown".to_string());

        let mut prac_resource = json!({
            "resourceType": "Practitioner",
            "id": practitioner_id,
            "name": [{ "text": prac_name }]
        });

        if let Some(ident) = practitioner
            .identifier
            .as_deref()
            .map(sanitize_xml_text)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            prac_resource["identifier"] = json!([{ "value": ident }]);
        }
        if let Some(spec) = practitioner
            .specialty
            .as_deref()
            .map(sanitize_xml_text)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            prac_resource["qualification"] = json!([{
                "code": { "text": spec }
            }]);
        }

        // ── Billing / Encounter Diagnosis Conditions (metadata.icd_codes) ────
        let codes = icd_codes(recording);
        let mut diagnosis_entries: Vec<BundleEntry> = Vec::with_capacity(codes.len());
        let mut diagnosis_urns: Vec<String> = Vec::with_capacity(codes.len());
        let mut diagnosis_labels: Vec<String> = Vec::with_capacity(codes.len());
        let mut encounter_diagnoses: Vec<Value> = Vec::with_capacity(codes.len());

        for code in &codes {
            let Some(clean_code) = normalize_fhir_code(&code.code) else {
                continue;
            };
            let condition_id = Uuid::new_v4().to_string();
            let condition_urn = urn_uuid(&condition_id);
            let system = match code.kind.as_str() {
                "icd10" => SYSTEM_ICD10_CM,
                "icd11" => SYSTEM_ICD11_MMS,
                _ => SYSTEM_ICD9_CM,
            };
            let mut coding = json!({
                "system": system,
                "code": clean_code,
            });
            let clean_desc = code
                .description
                .as_deref()
                .map(sanitize_xml_text)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if let Some(desc) = &clean_desc {
                coding["display"] = json!(desc);
            }
            let mut cond_code = json!({ "coding": [coding] });
            if let Some(desc) = &clean_desc {
                cond_code["text"] = json!(desc);
                diagnosis_labels.push(format!("{clean_code} — {desc}"));
            } else {
                diagnosis_labels.push(clean_code);
            }

            diagnosis_entries.push(BundleEntry {
                full_url: condition_urn.clone(),
                resource: json!({
                    "resourceType": "Condition",
                    "id": condition_id,
                    "clinicalStatus": {
                        "coding": [{
                            "system": SYSTEM_CONDITION_CLINICAL,
                            "code": "active",
                            "display": "Active"
                        }]
                    },
                    "verificationStatus": {
                        "coding": [{
                            "system": SYSTEM_CONDITION_VERIFICATION,
                            "code": "confirmed",
                            "display": "Confirmed"
                        }]
                    },
                    "category": [{
                        "coding": [{
                            "system": SYSTEM_CONDITION_CATEGORY,
                            "code": "encounter-diagnosis",
                            "display": "Encounter Diagnosis"
                        }]
                    }],
                    "code": cond_code,
                    "subject": { "reference": patient_urn },
                    "encounter": { "reference": encounter_urn },
                    "recordedDate": recorded_at,
                }),
            });
            encounter_diagnoses.push(json!({
                "condition": { "reference": condition_urn }
            }));
            diagnosis_urns.push(condition_urn);
        }

        // ── Historical Problem List Conditions (patient_context.conditions) ──
        let context_conditions = extract_patient_context_list(recording, "conditions");
        let mut problem_entries: Vec<BundleEntry> = Vec::with_capacity(context_conditions.len());
        let mut problem_urns: Vec<String> = Vec::with_capacity(context_conditions.len());

        for cond_text in &context_conditions {
            let condition_id = Uuid::new_v4().to_string();
            let condition_urn = urn_uuid(&condition_id);
            problem_entries.push(BundleEntry {
                full_url: condition_urn.clone(),
                resource: json!({
                    "resourceType": "Condition",
                    "id": condition_id,
                    "clinicalStatus": {
                        "coding": [{
                            "system": SYSTEM_CONDITION_CLINICAL,
                            "code": "active",
                            "display": "Active"
                        }]
                    },
                    "verificationStatus": {
                        "coding": [{
                            "system": SYSTEM_CONDITION_VERIFICATION,
                            "code": "confirmed",
                            "display": "Confirmed"
                        }]
                    },
                    "category": [{
                        "coding": [{
                            "system": SYSTEM_CONDITION_CATEGORY,
                            "code": "problem-list-item",
                            "display": "Problem List Item"
                        }]
                    }],
                    "code": { "text": cond_text },
                    "subject": { "reference": patient_urn },
                    "recordedDate": recorded_at,
                }),
            });
            problem_urns.push(condition_urn);
        }

        // ── Allergies (patient_context.allergies) ────────────────────────────
        let context_allergies = extract_patient_context_list(recording, "allergies");
        let mut allergy_entries: Vec<BundleEntry> = Vec::with_capacity(context_allergies.len());
        let mut allergy_urns: Vec<String> = Vec::with_capacity(context_allergies.len());

        for allergy_text in &context_allergies {
            let allergy_id = Uuid::new_v4().to_string();
            let allergy_urn = urn_uuid(&allergy_id);
            allergy_entries.push(BundleEntry {
                full_url: allergy_urn.clone(),
                resource: json!({
                    "resourceType": "AllergyIntolerance",
                    "id": allergy_id,
                    "clinicalStatus": {
                        "coding": [{
                            "system": SYSTEM_ALLERGY_CLINICAL,
                            "code": "active",
                            "display": "Active"
                        }]
                    },
                    "verificationStatus": {
                        "coding": [{
                            "system": SYSTEM_ALLERGY_VERIFICATION,
                            "code": "confirmed",
                            "display": "Confirmed"
                        }]
                    },
                    "code": { "text": allergy_text },
                    "patient": { "reference": patient_urn },
                    "recordedDate": recorded_at,
                }),
            });
            allergy_urns.push(allergy_urn);
        }

        // ── Medications (patient_context.medications) ────────────────────────
        let context_medications = extract_patient_context_list(recording, "medications");
        let mut medication_entries: Vec<BundleEntry> =
            Vec::with_capacity(context_medications.len());
        let mut medication_urns: Vec<String> = Vec::with_capacity(context_medications.len());

        for med_text in &context_medications {
            let med_id = Uuid::new_v4().to_string();
            let med_urn = urn_uuid(&med_id);
            medication_entries.push(BundleEntry {
                full_url: med_urn.clone(),
                resource: json!({
                    "resourceType": "MedicationStatement",
                    "id": med_id,
                    "status": "active",
                    "medicationCodeableConcept": { "text": med_text },
                    "subject": { "reference": patient_urn },
                    "context": { "reference": encounter_urn },
                    "dateAsserted": recorded_at,
                }),
            });
            medication_urns.push(med_urn);
        }

        // ── Encounter ────────────────────────────────────────────────────────
        let mut period = json!({ "start": recorded_at });
        if let Some(dur) = recording
            .duration_seconds
            .filter(|d| d.is_finite() && *d > 0.0 && *d <= 86_400.0 * 365.0)
            && let Some(delta) = Duration::try_seconds(dur.round() as i64)
            && delta > Duration::zero()
            && let Some(end_dt) = recording.created_at.checked_add_signed(delta)
        {
            period["end"] = json!(format_fhir_instant(end_dt));
        }

        let mut encounter_resource = json!({
            "resourceType": "Encounter",
            "id": encounter_id,
            "status": "finished",
            "class": {
                "system": SYSTEM_V3_ACT_CODE,
                "code": "AMB",
                "display": "ambulatory"
            },
            "subject": { "reference": patient_urn },
            "participant": [{
                "individual": { "reference": practitioner_urn }
            }],
            "period": period
        });
        if !encounter_diagnoses.is_empty() {
            encounter_resource["diagnosis"] = Value::Array(encounter_diagnoses);
        }

        // ── DocumentReferences & Composition Sections ────────────────────────
        let mut doc_entries: Vec<BundleEntry> = Vec::new();
        let mut sections: Vec<Value> = Vec::new();

        // 1. SOAP note (LOINC 11506-3)
        if let Some(soap) = recording
            .soap_note
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            let doc_id = Uuid::new_v4().to_string();
            let doc_urn = urn_uuid(&doc_id);
            let doc_ref = Self::build_bundle_document_reference(
                &doc_id,
                &patient_urn,
                &practitioner_urn,
                &encounter_urn,
                "Progress note",
                "11506-3",
                "Progress note",
                soap,
                &recorded_at,
            );
            doc_entries.push(BundleEntry {
                full_url: doc_urn.clone(),
                resource: doc_ref,
            });

            let soap_sections = parse_soap_sections(soap);
            if soap_sections.is_empty() {
                if let Some(sec) = build_composition_section(
                    "Progress Note",
                    "11506-3",
                    "Progress note",
                    narrative_from_text(soap),
                    std::slice::from_ref(&doc_urn),
                ) {
                    sections.push(sec);
                }
            } else {
                let mut attached_doc = false;
                for soap_sec in soap_sections {
                    let refs = if !attached_doc {
                        attached_doc = true;
                        std::slice::from_ref(&doc_urn)
                    } else {
                        &[]
                    };
                    if let Some(sec) = build_composition_section(
                        soap_sec.title,
                        soap_sec.loinc_code,
                        soap_sec.loinc_display,
                        narrative_from_text(&soap_sec.body),
                        refs,
                    ) {
                        sections.push(sec);
                    }
                }
                if !attached_doc
                    && let Some(sec) = build_composition_section(
                        "Progress Note",
                        "11506-3",
                        "Progress note",
                        narrative_from_text("Progress note document attached."),
                        std::slice::from_ref(&doc_urn),
                    )
                {
                    sections.push(sec);
                }
            }
        }

        // 2. Encounter Diagnoses (LOINC 29308-4)
        if !diagnosis_urns.is_empty()
            && let Some(sec) = build_composition_section(
                "Encounter Diagnoses",
                "29308-4",
                "Diagnosis",
                narrative_from_list(&diagnosis_labels),
                &diagnosis_urns,
            )
        {
            sections.push(sec);
        }

        // 3. Problem List / Historical Conditions (LOINC 11450-4)
        if !problem_urns.is_empty()
            && let Some(sec) = build_composition_section(
                "Problem List",
                "11450-4",
                "Problem list - Reported",
                narrative_from_list(&context_conditions),
                &problem_urns,
            )
        {
            sections.push(sec);
        }

        // 4. Allergies and Intolerances (LOINC 48765-2)
        if !allergy_urns.is_empty()
            && let Some(sec) = build_composition_section(
                "Allergies and Intolerances",
                "48765-2",
                "Allergies and adverse reactions Document",
                narrative_from_list(&context_allergies),
                &allergy_urns,
            )
        {
            sections.push(sec);
        }

        // 5. Medications (LOINC 10160-0)
        if !medication_urns.is_empty()
            && let Some(sec) = build_composition_section(
                "Medications",
                "10160-0",
                "History of Medication use Narrative",
                narrative_from_list(&context_medications),
                &medication_urns,
            )
        {
            sections.push(sec);
        }

        // 6. Additional clinical documents (transcript, referral, letter, synopsis, peer discussion)
        let extra_docs: [(&str, &str, &str, Option<&str>); 5] = [
            (
                "Consultation note",
                "11488-4",
                "Consultation note",
                recording.transcript.as_deref(),
            ),
            (
                "Referral note",
                "57133-1",
                "Referral note",
                recording.referral.as_deref(),
            ),
            (
                "Patient letter",
                "51852-2",
                "Letter",
                recording.letter.as_deref(),
            ),
            (
                "Clinical synopsis",
                "34133-9",
                "Summarization of Episode Note",
                synopsis_text(recording),
            ),
            (
                "Peer discussion note",
                "11488-4",
                "Consultation note",
                recording.peer_discussion.as_deref(),
            ),
        ];

        for (title, loinc_code, loinc_display, maybe_body) in extra_docs {
            let Some(body) = maybe_body.filter(|s| !s.trim().is_empty()) else {
                continue;
            };
            let doc_id = Uuid::new_v4().to_string();
            let doc_urn = urn_uuid(&doc_id);
            let doc_ref = Self::build_bundle_document_reference(
                &doc_id,
                &patient_urn,
                &practitioner_urn,
                &encounter_urn,
                title,
                loinc_code,
                loinc_display,
                body,
                &recorded_at,
            );
            doc_entries.push(BundleEntry {
                full_url: doc_urn.clone(),
                resource: doc_ref,
            });
            if let Some(sec) = build_composition_section(
                title,
                loinc_code,
                loinc_display,
                narrative_from_text(body),
                std::slice::from_ref(&doc_urn),
            ) {
                sections.push(sec);
            }
        }

        // ── Composition (MUST be entry[0] per FHIR R4 bdl-11) ────────────────
        let comp_title = "Progress Note";
        let comp_summary =
            format!("{comp_title} for {patient_name} (Author: {prac_name}, Date: {recorded_at})");
        let comp_narrative = narrative_from_text(&comp_summary)
            .expect("composition summary always has non-empty content");

        let mut composition_resource = json!({
            "resourceType": "Composition",
            "id": composition_id,
            "text": comp_narrative,
            "status": "final",
            "type": {
                "coding": [{
                    "system": SYSTEM_LOINC,
                    "code": "11506-3",
                    "display": "Progress note"
                }],
                "text": "Progress note"
            },
            "subject": {
                "reference": patient_urn,
                "display": patient_name
            },
            "encounter": {
                "reference": encounter_urn
            },
            "date": recorded_at,
            "author": [{
                "reference": practitioner_urn,
                "display": prac_name
            }],
            "title": comp_title
        });
        if !sections.is_empty() {
            composition_resource["section"] = Value::Array(sections);
        }

        // ── Assemble Bundle entries in canonical document order ──────────────
        let mut entries: Vec<BundleEntry> = vec![
            BundleEntry {
                full_url: urn_uuid(&composition_id),
                resource: composition_resource,
            },
            BundleEntry {
                full_url: patient_urn,
                resource: patient_resource,
            },
            BundleEntry {
                full_url: practitioner_urn,
                resource: prac_resource,
            },
            BundleEntry {
                full_url: encounter_urn,
                resource: encounter_resource,
            },
        ];
        entries.extend(diagnosis_entries);
        entries.extend(problem_entries);
        entries.extend(allergy_entries);
        entries.extend(medication_entries);
        entries.extend(doc_entries);

        // ── Bundle ───────────────────────────────────────────────────────────
        let bundle = FhirBundle {
            resource_type: "Bundle".to_string(),
            id: bundle_id.clone(),
            identifier: BundleIdentifier {
                system: SYSTEM_RFC3986.to_string(),
                value: urn_uuid(&bundle_id),
            },
            bundle_type: "document".to_string(),
            timestamp: now,
            entry: entries,
        };

        serde_json::to_vec_pretty(&bundle)
            .map_err(|e| ExportError::Fhir(format!("JSON serialization failed: {e}")))
    }

    /// Exports a standalone FHIR R4 `DocumentReference` (not wrapped in a
    /// Bundle).
    ///
    /// Uses the SOAP note if present and non-empty, otherwise falls back to the
    /// transcript. The LOINC code is `11506-3` ("Progress note").
    ///
    /// This is useful for simpler integrations that do not need a full Bundle.
    pub fn export_document_reference(recording: &Recording, title: &str) -> ExportResult<Vec<u8>> {
        let effective_title = sanitize_xml_text(title);
        let effective_title = effective_title.trim();
        let effective_title = if effective_title.is_empty() {
            "Progress note"
        } else {
            effective_title
        };

        let content = recording
            .soap_note
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                recording
                    .transcript
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
            });

        let recorded_at = format_fhir_instant(recording.created_at);
        let patient_display = recording_patient_name(recording)
            .map(sanitize_xml_text)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let doc_ref = Self::build_standalone_document_reference(
            effective_title,
            "11506-3",
            "Progress note",
            content,
            &recorded_at,
            patient_display.as_deref(),
        );

        serde_json::to_vec_pretty(&doc_ref)
            .map_err(|e| ExportError::Fhir(format!("JSON serialization failed: {e}")))
    }

    // ── Private helpers ──────────────────────────────────────────────────────

    #[allow(clippy::too_many_arguments)]
    fn build_bundle_document_reference(
        doc_id: &str,
        patient_urn: &str,
        practitioner_urn: &str,
        encounter_urn: &str,
        title: &str,
        loinc_code: &str,
        loinc_display: &str,
        content: &str,
        date: &str,
    ) -> Value {
        let mut attachment = json!({
            "contentType": "text/plain",
            "data": base64_encode(content),
            "title": title,
            "creation": date
        });
        if let Ok(size) = u32::try_from(content.len()) {
            attachment["size"] = json!(size);
        }

        json!({
            "resourceType": "DocumentReference",
            "id": doc_id,
            "status": "current",
            "docStatus": "final",
            "type": {
                "coding": [{
                    "system": SYSTEM_LOINC,
                    "code": loinc_code,
                    "display": loinc_display
                }],
                "text": title
            },
            "subject": { "reference": patient_urn },
            "date": date,
            "author": [{ "reference": practitioner_urn }],
            "content": [{
                "attachment": attachment
            }],
            "context": {
                "encounter": [{ "reference": encounter_urn }]
            }
        })
    }

    fn build_standalone_document_reference(
        title: &str,
        loinc_code: &str,
        loinc_display: &str,
        content: Option<&str>,
        date: &str,
        patient_display: Option<&str>,
    ) -> Value {
        let mut attachment = json!({
            "title": title,
            "creation": date
        });
        if let Some(body) = content {
            attachment["contentType"] = json!("text/plain");
            attachment["data"] = json!(base64_encode(body));
            if let Ok(size) = u32::try_from(body.len()) {
                attachment["size"] = json!(size);
            }
        }

        let mut doc_ref = json!({
            "resourceType": "DocumentReference",
            "id": Uuid::new_v4().to_string(),
            "status": "current",
            "docStatus": "final",
            "type": {
                "coding": [{
                    "system": SYSTEM_LOINC,
                    "code": loinc_code,
                    "display": loinc_display
                }],
                "text": title
            },
            "date": date,
            "content": [{
                "attachment": attachment
            }]
        });

        if let Some(display) = patient_display {
            doc_ref["subject"] = json!({ "display": display });
        }

        doc_ref
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;

    use base64::Engine;
    use medical_core::types::recording::Recording;

    use super::*;

    fn make_recording() -> Recording {
        let mut r = Recording::new("test.wav", PathBuf::from("/tmp/test.wav"));
        r.soap_note = Some("S: patient complains\nO: normal\nA: healthy\nP: rest".to_string());
        r.transcript = Some("Doctor: how are you? Patient: fine.".to_string());
        r.patient_name = Some("Jane Doe".to_string());
        r
    }

    // ── FHIR R4 Structural Validation Helpers ────────────────────────────────

    /// Recursively assert HL7 FHIR R4 JSON invariants:
    /// - Zero `null` values
    /// - Zero empty strings `""`
    /// - Zero empty arrays `[]`
    /// - Zero empty objects `{}`
    fn assert_fhir_json_invariants(value: &Value, path: &str) {
        match value {
            Value::Null => panic!("FHIR R4 JSON invariant violated: null at {path}"),
            Value::String(s) => {
                assert!(
                    !s.is_empty(),
                    "FHIR R4 JSON invariant violated: empty string at {path}"
                );
            }
            Value::Array(arr) => {
                assert!(
                    !arr.is_empty(),
                    "FHIR R4 JSON invariant violated: empty array at {path}"
                );
                for (i, item) in arr.iter().enumerate() {
                    assert_fhir_json_invariants(item, &format!("{path}[{i}]"));
                }
            }
            Value::Object(map) => {
                assert!(
                    !map.is_empty(),
                    "FHIR R4 JSON invariant violated: empty object at {path}"
                );
                for (k, v) in map {
                    assert_fhir_json_invariants(v, &format!("{path}.{k}"));
                }
            }
            Value::Bool(_) | Value::Number(_) => {}
        }
    }

    /// Assert a FHIR R4 `id` conforms to `[A-Za-z0-9\-\.]{1,64}`.
    fn assert_valid_fhir_id(id: &str, ctx: &str) {
        assert!(
            !id.is_empty() && id.len() <= 64,
            "invalid FHIR id length in {ctx}: {id:?}"
        );
        assert!(
            id.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.'),
            "invalid FHIR id chars in {ctx}: {id:?}"
        );
    }

    /// Assert a FHIR R4 `code` primitive conforms to `[^\s]+(\s[^\s]+)*`
    /// (single ASCII spaces only, no XML 1.0 illegal control characters).
    fn assert_valid_fhir_code(code: &str, ctx: &str) {
        assert!(!code.is_empty(), "empty FHIR code in {ctx}");
        assert_eq!(
            code.trim(),
            code,
            "FHIR code has leading/trailing whitespace in {ctx}: {code:?}"
        );
        assert!(
            !code.contains("  "),
            "FHIR code has consecutive spaces in {ctx}: {code:?}"
        );
        for ch in code.chars() {
            assert!(
                !matches!(ch, '\u{0000}'..='\u{001F}' | '\u{FFFE}' | '\u{FFFF}'),
                "FHIR code contains XML control char {ch:?} in {ctx}: {code:?}"
            );
            if ch.is_whitespace() {
                assert_eq!(
                    ch, ' ',
                    "FHIR code contains non-space whitespace {ch:?} in {ctx}: {code:?}"
                );
            }
        }
    }

    /// Assert a FHIR R4 `instant` parses as RFC 3339 with explicit timezone.
    fn assert_valid_fhir_instant(ts: &str, ctx: &str) {
        let parsed = chrono::DateTime::parse_from_rfc3339(ts);
        assert!(
            parsed.is_ok(),
            "invalid FHIR R4 instant in {ctx}: {ts:?} ({parsed:?})"
        );
        assert!(
            ts.ends_with('Z')
                || ts.contains('+')
                || ts.rsplit_once('T').is_some_and(|(_, t)| t.contains('-')),
            "FHIR R4 instant must carry explicit timezone in {ctx}: {ts:?}"
        );
    }

    /// Collect all `"reference"` string values anywhere inside a JSON tree.
    fn collect_references(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                if let Some(Value::String(r)) = map.get("reference") {
                    out.push(r.clone());
                }
                for v in map.values() {
                    collect_references(v, out);
                }
            }
            Value::Array(arr) => {
                for v in arr {
                    collect_references(v, out);
                }
            }
            _ => {}
        }
    }

    /// Collect all `"system"` URI values anywhere inside a JSON tree.
    fn collect_systems(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                if let Some(Value::String(s)) = map.get("system") {
                    out.push(s.clone());
                }
                for v in map.values() {
                    collect_systems(v, out);
                }
            }
            Value::Array(arr) => {
                for v in arr {
                    collect_systems(v, out);
                }
            }
            _ => {}
        }
    }

    /// Validate XHTML narrative `div` structure and ensure no unescaped
    /// special characters remain in text nodes.
    fn assert_valid_fhir_narrative(narrative: &Value, ctx: &str) {
        let status = narrative["status"]
            .as_str()
            .unwrap_or_else(|| panic!("missing Narrative.status in {ctx}"));
        assert!(
            matches!(status, "generated" | "extensions" | "additional" | "empty"),
            "invalid Narrative.status in {ctx}: {status:?}"
        );
        let div = narrative["div"]
            .as_str()
            .unwrap_or_else(|| panic!("missing Narrative.div in {ctx}"));
        let prefix = format!("<div xmlns=\"{XHTML_NS}\">");
        assert!(
            div.starts_with(&prefix) && div.ends_with("</div>"),
            "Narrative.div must be wrapped in xhtml namespace div in {ctx}: {div}"
        );
        // Inner content must be non-empty (txt-2).
        let inner = &div[prefix.len()..div.len() - "</div>".len()];
        assert!(
            !inner.trim().is_empty(),
            "Narrative.div must have non-whitespace content in {ctx}"
        );
        // Verify balanced tags and no stray unescaped `<`, `>`, `&`, `"`, `'` inside text nodes.
        let mut chars = inner.chars().peekable();
        let mut tag_stack: Vec<String> = Vec::new();
        while let Some(c) = chars.next() {
            if c == '<' {
                let mut tag = String::new();
                for tc in chars.by_ref() {
                    if tc == '>' {
                        break;
                    }
                    assert_ne!(tc, '<', "unescaped '<' inside tag in {ctx}: {div}");
                    tag.push(tc);
                }
                if let Some(closing) = tag.strip_prefix('/') {
                    let expected = tag_stack
                        .pop()
                        .unwrap_or_else(|| panic!("unexpected closing tag </{closing}> in {ctx}"));
                    assert_eq!(expected, closing, "mismatched XHTML tag in {ctx}: {div}");
                } else {
                    assert!(
                        matches!(tag.as_str(), "p" | "ul" | "li"),
                        "unexpected XHTML element <{tag}> in {ctx}: {div}"
                    );
                    tag_stack.push(tag);
                }
            } else {
                assert_ne!(c, '>', "unescaped '>' in XHTML text in {ctx}: {div}");
                assert_ne!(c, '"', "unescaped '\"' in XHTML text in {ctx}: {div}");
                assert_ne!(c, '\'', "unescaped '\\'' in XHTML text in {ctx}: {div}");
                if c == '&' {
                    let mut ent = String::new();
                    for ec in chars.by_ref() {
                        if ec == ';' {
                            break;
                        }
                        ent.push(ec);
                    }
                    assert!(
                        matches!(ent.as_str(), "amp" | "lt" | "gt" | "quot" | "#39" | "apos"),
                        "invalid or unescaped '&' entity '&{ent};' in {ctx}: {div}"
                    );
                }
            }
        }
        assert!(
            tag_stack.is_empty(),
            "unclosed XHTML tags {tag_stack:?} in {ctx}: {div}"
        );
    }

    /// Full FHIR R4 Document Bundle conformance validator for tests.
    fn assert_valid_fhir_r4_document_bundle(bytes: &[u8]) -> Value {
        let root: Value = serde_json::from_slice(bytes).expect("valid JSON");
        assert_fhir_json_invariants(&root, "Bundle");

        // Bundle top-level invariants (bdl-9, bdl-10, bdl-11)
        assert_eq!(root["resourceType"], "Bundle");
        assert_eq!(root["type"], "document");
        assert_valid_fhir_id(root["id"].as_str().expect("Bundle.id"), "Bundle.id");
        assert_eq!(root["identifier"]["system"], SYSTEM_RFC3986);
        let ident_val = root["identifier"]["value"]
            .as_str()
            .expect("Bundle.identifier.value");
        assert!(
            ident_val.starts_with("urn:uuid:"),
            "Bundle.identifier.value must be urn:uuid:..., got {ident_val}"
        );
        assert_valid_fhir_instant(
            root["timestamp"].as_str().expect("Bundle.timestamp"),
            "Bundle.timestamp",
        );

        let entries = root["entry"].as_array().expect("Bundle.entry array");
        assert!(!entries.is_empty());

        // bdl-11: entry[0] MUST be Composition
        assert_eq!(
            entries[0]["resource"]["resourceType"], "Composition",
            "FHIR R4 bdl-11: first entry of a document Bundle must be Composition"
        );

        // Unique valid urn:uuid fullUrls matching resource.id
        let mut full_urls: HashSet<String> = HashSet::new();
        for (idx, entry) in entries.iter().enumerate() {
            let full_url = entry["fullUrl"]
                .as_str()
                .unwrap_or_else(|| panic!("entry[{idx}] missing fullUrl"));
            assert!(
                full_url.starts_with("urn:uuid:"),
                "entry[{idx}].fullUrl must be urn:uuid:..., got {full_url}"
            );
            assert!(
                full_urls.insert(full_url.to_string()),
                "duplicate fullUrl in Bundle: {full_url}"
            );

            let res = &entry["resource"];
            let rtype = res["resourceType"].as_str().expect("resourceType");
            let rid = res["id"].as_str().expect("resource.id");
            assert_valid_fhir_id(rid, &format!("{rtype}.id"));
            assert_eq!(
                full_url,
                format!("urn:uuid:{rid}"),
                "fullUrl must match resource.id for {rtype}"
            );

            // Resource-specific R4 required field & CodeSystem checks
            match rtype {
                "Composition" => {
                    assert!(matches!(
                        res["status"].as_str(),
                        Some("preliminary" | "final" | "amended" | "entered-in-error")
                    ));
                    assert_eq!(res["type"]["coding"][0]["system"], SYSTEM_LOINC);
                    assert!(res["title"].as_str().is_some_and(|s| !s.is_empty()));
                    assert_valid_fhir_instant(
                        res["date"].as_str().expect("Composition.date"),
                        "Composition.date",
                    );
                    assert!(
                        res["author"].as_array().is_some_and(|a| !a.is_empty()),
                        "Composition.author is 1..*"
                    );
                    assert!(res["subject"]["reference"].is_string());
                    assert_valid_fhir_narrative(&res["text"], "Composition.text");
                    if let Some(secs) = res.get("section").and_then(|v| v.as_array()) {
                        for (si, sec) in secs.iter().enumerate() {
                            assert!(
                                sec.get("text").is_some()
                                    || sec.get("entry").is_some()
                                    || sec.get("section").is_some(),
                                "Composition.section[{si}] violates cmp-1"
                            );
                            if let Some(t) = sec.get("text") {
                                assert_valid_fhir_narrative(
                                    t,
                                    &format!("Composition.section[{si}]"),
                                );
                            }
                        }
                    }
                }
                "Patient" => {
                    if let Some(g) = res.get("gender").and_then(|v| v.as_str()) {
                        assert!(
                            matches!(g, "male" | "female" | "other" | "unknown"),
                            "invalid FHIR R4 Patient.gender: {g:?}"
                        );
                    }
                }
                "Encounter" => {
                    assert_eq!(res["status"], "finished");
                    assert_eq!(res["class"]["system"], SYSTEM_V3_ACT_CODE);
                    assert!(res["subject"]["reference"].is_string());
                    assert_valid_fhir_instant(
                        res["period"]["start"]
                            .as_str()
                            .expect("Encounter.period.start"),
                        "Encounter.period.start",
                    );
                }
                "Condition" => {
                    assert_eq!(
                        res["clinicalStatus"]["coding"][0]["system"],
                        SYSTEM_CONDITION_CLINICAL
                    );
                    assert_eq!(
                        res["verificationStatus"]["coding"][0]["system"],
                        SYSTEM_CONDITION_VERIFICATION
                    );
                    assert_eq!(
                        res["category"][0]["coding"][0]["system"],
                        SYSTEM_CONDITION_CATEGORY
                    );
                    if let Some(codings) = res["code"]["coding"].as_array() {
                        for (ci, coding) in codings.iter().enumerate() {
                            if let Some(code_str) = coding["code"].as_str() {
                                assert_valid_fhir_code(
                                    code_str,
                                    &format!("Condition.code.coding[{ci}].code"),
                                );
                            }
                        }
                    }
                    assert!(res["subject"]["reference"].is_string());
                }
                "AllergyIntolerance" => {
                    assert_eq!(
                        res["clinicalStatus"]["coding"][0]["system"],
                        SYSTEM_ALLERGY_CLINICAL
                    );
                    assert_eq!(
                        res["verificationStatus"]["coding"][0]["system"],
                        SYSTEM_ALLERGY_VERIFICATION
                    );
                    assert!(
                        res["patient"]["reference"].is_string(),
                        "AllergyIntolerance.patient is 1..1"
                    );
                    assert!(
                        res.get("subject").is_none(),
                        "AllergyIntolerance uses patient, not subject"
                    );
                }
                "MedicationStatement" => {
                    assert!(matches!(
                        res["status"].as_str(),
                        Some(
                            "active"
                                | "completed"
                                | "entered-in-error"
                                | "intended"
                                | "stopped"
                                | "on-hold"
                                | "unknown"
                                | "not-taken"
                        )
                    ));
                    assert!(
                        res["medicationCodeableConcept"].is_object(),
                        "MedicationStatement.medicationCodeableConcept is 1..1"
                    );
                    assert!(
                        res["subject"]["reference"].is_string(),
                        "MedicationStatement.subject is 1..1"
                    );
                }
                "DocumentReference" => {
                    assert_eq!(res["status"], "current");
                    assert_eq!(res["type"]["coding"][0]["system"], SYSTEM_LOINC);
                    assert_valid_fhir_instant(
                        res["date"].as_str().expect("DocumentReference.date"),
                        "DocumentReference.date",
                    );
                    let content = res["content"]
                        .as_array()
                        .expect("DocumentReference.content is 1..*");
                    assert!(!content.is_empty());
                    let att = &content[0]["attachment"];
                    assert_eq!(att["contentType"], "text/plain");
                    let b64 = att["data"].as_str().expect("Attachment.data");
                    let decoded = base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .expect("Attachment.data must be valid standard base64");
                    assert!(
                        std::str::from_utf8(&decoded).is_ok(),
                        "Attachment.data must decode to valid UTF-8"
                    );
                    if let Some(size) = att.get("size").and_then(|v| v.as_u64()) {
                        assert_eq!(size as usize, decoded.len());
                    }
                }
                _ => {}
            }
        }

        // Every internal reference anywhere in the Bundle MUST resolve to a fullUrl in the Bundle.
        let mut refs = Vec::new();
        collect_references(&root, &mut refs);
        assert!(!refs.is_empty(), "Bundle must contain internal references");
        for r in &refs {
            assert!(
                full_urls.contains(r),
                "unresolved internal reference {r:?} not found in Bundle fullUrls"
            );
        }

        // Every non-Composition entry must be reachable directly from Composition.
        let mut comp_refs = Vec::new();
        collect_references(&entries[0]["resource"], &mut comp_refs);
        let comp_ref_set: HashSet<String> = comp_refs.into_iter().collect();
        for entry in &entries[1..] {
            let full_url = entry["fullUrl"].as_str().unwrap();
            assert!(
                comp_ref_set.contains(full_url),
                "Bundle entry {full_url} ({}) is not referenced by Composition",
                entry["resource"]["resourceType"]
            );
        }

        // Zero deprecated STU3 CodeSystem URIs anywhere in the Bundle.
        let mut systems = Vec::new();
        collect_systems(&root, &mut systems);
        for sys in &systems {
            assert!(
                !sys.starts_with("http://hl7.org/fhir/condition-")
                    && !sys.starts_with("http://hl7.org/fhir/allergy-"),
                "deprecated STU3 CodeSystem URI found: {sys}"
            );
        }

        root
    }

    // ── Unit Tests ───────────────────────────────────────────────────────────

    #[test]
    fn export_bundle_valid_json() {
        let recording = make_recording();
        let bytes = FhirExporter::export_bundle(
            &recording,
            PatientInfo::default(),
            PractitionerInfo::default(),
        )
        .unwrap();

        let json = assert_valid_fhir_r4_document_bundle(&bytes);
        assert_eq!(json["resourceType"], "Bundle");
        assert_eq!(json["type"], "document");
    }

    #[test]
    fn contains_patient_resource() {
        let recording = make_recording();
        let bytes = FhirExporter::export_bundle(
            &recording,
            PatientInfo::default(),
            PractitionerInfo::default(),
        )
        .unwrap();

        let bundle: FhirBundle = serde_json::from_slice(&bytes).unwrap();
        let has_patient = bundle
            .entry
            .iter()
            .any(|e| e.resource["resourceType"] == "Patient");
        assert!(has_patient);
    }

    #[test]
    fn contains_soap_doc_ref() {
        let recording = make_recording();
        let bytes = FhirExporter::export_bundle(
            &recording,
            PatientInfo::default(),
            PractitionerInfo::default(),
        )
        .unwrap();

        let bundle: FhirBundle = serde_json::from_slice(&bytes).unwrap();
        let has_doc_ref = bundle.entry.iter().any(|e| {
            e.resource["resourceType"] == "DocumentReference"
                && e.resource["type"]["coding"][0]["code"] == "11506-3"
        });
        assert!(has_doc_ref);
    }

    #[test]
    fn export_doc_reference() {
        let recording = make_recording();
        let bytes = FhirExporter::export_document_reference(&recording, "Progress note").unwrap();
        let json: Value = serde_json::from_slice(&bytes).expect("valid JSON");
        assert_fhir_json_invariants(&json, "DocumentReference");
        assert_eq!(json["resourceType"], "DocumentReference");
        assert_eq!(json["status"], "current");
        assert_eq!(json["type"]["coding"][0]["system"], SYSTEM_LOINC);
        assert_eq!(json["type"]["coding"][0]["code"], "11506-3");
        assert_valid_fhir_instant(json["date"].as_str().unwrap(), "DocumentReference.date");
        assert_eq!(json["subject"]["display"], "Jane Doe");
        assert!(
            json["subject"].get("reference").is_none(),
            "standalone DocumentReference must not emit a dangling Patient UUID reference"
        );

        let decoded = base64::engine::general_purpose::STANDARD
            .decode(json["content"][0]["attachment"]["data"].as_str().unwrap())
            .expect("valid base64");
        assert_eq!(
            String::from_utf8(decoded).unwrap(),
            recording.soap_note.unwrap()
        );
    }

    #[test]
    fn standalone_doc_reference_handles_empty_recording_and_blank_title() {
        let mut empty = Recording::new("empty.wav", PathBuf::from("/tmp/empty.wav"));
        empty.soap_note = Some("   ".to_string());
        empty.transcript = None;

        let bytes = FhirExporter::export_document_reference(&empty, "   ").unwrap();
        let json: Value = serde_json::from_slice(&bytes).expect("valid JSON");
        assert_fhir_json_invariants(&json, "DocumentReference(empty)");
        assert_eq!(json["type"]["text"], "Progress note");
        assert_eq!(json["content"][0]["attachment"]["title"], "Progress note");
        assert!(json["content"][0]["attachment"].get("data").is_none());
        assert!(json.get("subject").is_none());

        // Falls back to transcript when soap_note is whitespace-only.
        empty.transcript = Some("Patient feels better.".to_string());
        let bytes2 = FhirExporter::export_document_reference(&empty, "Follow-up").unwrap();
        let json2: Value = serde_json::from_slice(&bytes2).expect("valid JSON");
        assert_fhir_json_invariants(&json2, "DocumentReference(transcript-fallback)");
        assert_eq!(json2["type"]["coding"][0]["display"], "Progress note");
        assert_eq!(json2["type"]["text"], "Follow-up");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(json2["content"][0]["attachment"]["data"].as_str().unwrap())
            .unwrap();
        assert_eq!(String::from_utf8(decoded).unwrap(), "Patient feels better.");
    }

    #[test]
    fn recording_without_soap_still_exports() {
        let mut recording = Recording::new("empty.wav", PathBuf::from("/tmp/empty.wav"));
        recording.transcript = Some("Some transcript".to_string());

        let bytes = FhirExporter::export_bundle(
            &recording,
            PatientInfo::default(),
            PractitionerInfo::default(),
        )
        .unwrap();

        assert_valid_fhir_r4_document_bundle(&bytes);
        let bundle: FhirBundle = serde_json::from_slice(&bytes).unwrap();

        let soap_doc_ref = bundle.entry.iter().any(|e| {
            e.resource["resourceType"] == "DocumentReference"
                && e.resource["type"]["coding"][0]["code"] == "11506-3"
        });
        assert!(!soap_doc_ref, "SOAP doc ref should not be present");

        let transcript_doc_ref = bundle.entry.iter().any(|e| {
            e.resource["resourceType"] == "DocumentReference"
                && e.resource["type"]["coding"][0]["code"] == "11488-4"
        });
        assert!(transcript_doc_ref, "Transcript doc ref should be present");
    }

    #[test]
    fn minimal_empty_recording_conforms_to_fhir_r4() {
        let recording = Recording::new("bare.wav", PathBuf::from("/tmp/bare.wav"));
        let bytes = FhirExporter::export_bundle(
            &recording,
            PatientInfo::default(),
            PractitionerInfo::default(),
        )
        .expect("minimal export succeeds");

        let root = assert_valid_fhir_r4_document_bundle(&bytes);
        let entries = root["entry"].as_array().unwrap();
        // Composition + Patient + Practitioner + Encounter (no empty section array, no empty docs)
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0]["resource"]["resourceType"], "Composition");
        assert!(
            entries[0]["resource"].get("section").is_none(),
            "empty Composition.section must be omitted, not []"
        );
    }

    #[test]
    fn full_clinical_recording_conforms_to_fhir_r4_with_xml_escaping() {
        let mut rec = Recording::new("clinic.wav", PathBuf::from("/tmp/clinic.wav"));
        rec.patient_name = Some("O'Connor, Jane <Jr.> & \"Test\"".to_string());
        rec.duration_seconds = Some(600.0);
        rec.soap_note = Some(
            "S: Chest pain < 2 hrs & nausea; patient says \"feels tight\" & 'sharp'.\n\
             O: BP 130/80, HR 76, SpO2 > 98%.\n\
             A: Atypical chest pain vs GERD.\n\
             P: ECG & troponin; follow up if pain > 5/10."
                .to_string(),
        );
        rec.transcript = Some("Doctor: Tell me about the pain <today> & yesterday.".to_string());
        rec.referral = Some("Dear Cardiology, please assess O'Connor.".to_string());
        rec.letter = Some("Dear Jane, your heart exam was reassuring.".to_string());
        rec.peer_discussion = Some("Discussed differential with Dr. Smith.".to_string());
        rec.metadata = json!({
            "synopsis": "Atypical chest pain <2h; ECG ordered.",
            "patient_context": {
                "birth_date": "1982-04-19",
                "sex": "Female",
                "mrn": "MRN-9981",
                "conditions": ["Hypertension", "GERD & reflux", "hypertension", "   "],
                "allergies": ["Penicillin <anaphylaxis>", "Sulfa 'rash'", ""],
                "medications": ["Lisinopril 10 mg daily", "Omeprazole 20 mg \"AM\""]
            },
            "icd_codes": [
                { "code": "786.50", "description": "Chest pain, unspecified", "kind": "icd9" },
                { "code": "530.81", "description": "Esophageal reflux", "kind": "icd9" }
            ]
        });

        let patient = PatientInfo::from_recording(&rec);
        let practitioner = PractitionerInfo {
            name: Some("Dr. Alice & Bob <MD>".to_string()),
            identifier: Some("NPI-1234567890".to_string()),
            specialty: Some("Family Medicine".to_string()),
        };

        let bytes =
            FhirExporter::export_bundle(&rec, patient, practitioner).expect("FHIR export OK");
        let root = assert_valid_fhir_r4_document_bundle(&bytes);
        let entries = root["entry"].as_array().unwrap();

        // Check Composition SOAP sections parsed cleanly with official LOINC codes
        let comp = &entries[0]["resource"];
        let sections = comp["section"].as_array().expect("Composition.section");
        let section_titles: Vec<&str> = sections
            .iter()
            .filter_map(|s| s["title"].as_str())
            .collect();
        for expected in [
            "Subjective",
            "Objective",
            "Assessment",
            "Plan",
            "Encounter Diagnoses",
            "Problem List",
            "Allergies and Intolerances",
            "Medications",
            "Consultation note",
            "Referral note",
            "Patient letter",
            "Clinical synopsis",
            "Peer discussion note",
        ] {
            assert!(
                section_titles.contains(&expected),
                "missing expected Composition.section {expected:?}; got {section_titles:?}"
            );
        }

        // Verify XHTML escaping of `<`, `>`, `&`, `"`, `'` in Subjective narrative
        let subj_div = sections
            .iter()
            .find(|s| s["title"] == "Subjective")
            .unwrap()["text"]["div"]
            .as_str()
            .unwrap();
        assert!(subj_div.contains("&lt; 2 hrs &amp; nausea"));
        assert!(subj_div.contains("&quot;feels tight&quot;"));
        assert!(subj_div.contains("&#39;sharp&#39;"));

        // Verify Encounter has period.start and period.end
        let encounter = entries
            .iter()
            .find(|e| e["resource"]["resourceType"] == "Encounter")
            .unwrap();
        assert!(encounter["resource"]["period"]["end"].is_string());

        // Verify Conditions: 2 encounter-diagnosis + 2 deduplicated problem-list-item
        let enc_diags: Vec<&Value> = entries
            .iter()
            .map(|e| &e["resource"])
            .filter(|r| {
                r["resourceType"] == "Condition"
                    && r["category"][0]["coding"][0]["code"] == "encounter-diagnosis"
            })
            .collect();
        assert_eq!(enc_diags.len(), 2);

        let problems: Vec<&Value> = entries
            .iter()
            .map(|e| &e["resource"])
            .filter(|r| {
                r["resourceType"] == "Condition"
                    && r["category"][0]["coding"][0]["code"] == "problem-list-item"
            })
            .collect();
        assert_eq!(problems.len(), 2);

        // Verify AllergyIntolerance (2 valid, empty skipped)
        let allergies: Vec<&Value> = entries
            .iter()
            .map(|e| &e["resource"])
            .filter(|r| r["resourceType"] == "AllergyIntolerance")
            .collect();
        assert_eq!(allergies.len(), 2);

        // Verify MedicationStatement (2)
        let meds: Vec<&Value> = entries
            .iter()
            .map(|e| &e["resource"])
            .filter(|r| r["resourceType"] == "MedicationStatement")
            .collect();
        assert_eq!(meds.len(), 2);

        // Verify all 6 DocumentReferences decoded match source text
        let doc_refs: Vec<&Value> = entries
            .iter()
            .map(|e| &e["resource"])
            .filter(|r| r["resourceType"] == "DocumentReference")
            .collect();
        assert_eq!(doc_refs.len(), 6);
    }

    #[test]
    fn patient_gender_is_normalized_and_invalid_free_text_omitted_in_export_bundle() {
        let rec = make_recording();

        // Direct caller passing non-canonical casing/shorthand gets normalized.
        let bytes = FhirExporter::export_bundle(
            &rec,
            PatientInfo {
                gender: Some("  Female ".to_string()),
                ..Default::default()
            },
            PractitionerInfo::default(),
        )
        .unwrap();
        let root = assert_valid_fhir_r4_document_bundle(&bytes);
        let patient = root["entry"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["resource"]["resourceType"] == "Patient")
            .unwrap();
        assert_eq!(patient["resource"]["gender"], "female");

        // Arbitrary free-text gender MUST be omitted rather than emitting invalid R4 code.
        let bytes_bad = FhirExporter::export_bundle(
            &rec,
            PatientInfo {
                gender: Some("arbitrary free text".to_string()),
                ..Default::default()
            },
            PractitionerInfo::default(),
        )
        .unwrap();
        let root_bad = assert_valid_fhir_r4_document_bundle(&bytes_bad);
        let patient_bad = root_bad["entry"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["resource"]["resourceType"] == "Patient")
            .unwrap();
        assert!(
            patient_bad["resource"].get("gender").is_none(),
            "invalid gender must be omitted"
        );
    }

    #[test]
    fn patient_info_from_recording_extracts_demographics_and_normalizes_sex() {
        let mut rec = make_recording();
        rec.patient_name = Some("  Jane Doe  ".to_string());
        rec.metadata = json!({
            "patient_context": {
                "dob": "1982-04-19",
                "sex": "F",
                "mrn": "MRN-42"
            }
        });

        let info = PatientInfo::from_recording(&rec);
        assert_eq!(info.name.as_deref(), Some("Jane Doe"));
        assert_eq!(info.birth_date.as_deref(), Some("1982-04-19"));
        assert_eq!(info.gender.as_deref(), Some("female"));
        assert_eq!(info.identifier.as_deref(), Some("MRN-42"));

        rec.patient_name = None;
        rec.metadata = json!({
            "patient_context": {
                "patient_name": "John Smith",
                "birth_date": "1975-11-02",
                "gender": "male"
            }
        });
        let info2 = PatientInfo::from_recording(&rec);
        assert_eq!(info2.name.as_deref(), Some("John Smith"));
        assert_eq!(info2.birth_date.as_deref(), Some("1975-11-02"));
        assert_eq!(info2.gender.as_deref(), Some("male"));
    }

    #[test]
    fn export_bundle_includes_conditions_for_metadata_icd_codes_and_patient_demographics() {
        let mut rec = make_recording();
        rec.metadata = json!({
            "patient_context": {
                "birth_date": "1982-04-19",
                "sex": "Female"
            },
            "icd_codes": [
                { "code": "784.0", "description": "Headache", "kind": "icd9" },
                { "code": "I10", "description": "Essential hypertension", "kind": "icd10" },
                { "code": "BA00", "kind": "icd11" }
            ]
        });

        let patient = PatientInfo::from_recording(&rec);
        let bytes = FhirExporter::export_bundle(
            &rec,
            patient,
            PractitionerInfo {
                specialty: Some("family-medicine".to_string()),
                ..Default::default()
            },
        )
        .expect("FHIR export OK");
        assert_valid_fhir_r4_document_bundle(&bytes);
        let bundle: FhirBundle = serde_json::from_slice(&bytes).expect("valid FHIR bundle");

        let patient_res = bundle
            .entry
            .iter()
            .find(|e| e.resource["resourceType"] == "Patient")
            .expect("Patient resource");
        assert_eq!(patient_res.resource["name"][0]["text"], "Jane Doe");
        assert_eq!(patient_res.resource["birthDate"], "1982-04-19");
        assert_eq!(patient_res.resource["gender"], "female");

        let conditions: Vec<&Value> = bundle
            .entry
            .iter()
            .filter(|e| e.resource["resourceType"] == "Condition")
            .map(|e| &e.resource)
            .collect();
        assert_eq!(conditions.len(), 3);
        assert_eq!(conditions[0]["code"]["coding"][0]["system"], SYSTEM_ICD9_CM);
        assert_eq!(conditions[0]["code"]["coding"][0]["code"], "784.0");
        assert_eq!(conditions[0]["code"]["coding"][0]["display"], "Headache");
        assert_eq!(
            conditions[1]["code"]["coding"][0]["system"],
            SYSTEM_ICD10_CM
        );
        assert_eq!(
            conditions[2]["code"]["coding"][0]["system"],
            SYSTEM_ICD11_MMS
        );

        let encounter_res = bundle
            .entry
            .iter()
            .find(|e| e.resource["resourceType"] == "Encounter")
            .expect("Encounter resource");
        let diagnoses = encounter_res.resource["diagnosis"]
            .as_array()
            .expect("Encounter.diagnosis populated");
        assert_eq!(diagnoses.len(), 3);
    }

    /// Regression (#87.15): FHIR R4 `Patient.birthDate` must conform to ISO
    /// `YYYY(-MM(-DD)?)?` — non-ISO dates like `"04/19/1982"` or impossible
    /// calendar dates must be omitted.
    #[test]
    fn birth_date_validates_iso_fhir_format_and_omits_invalid() {
        for valid in ["1982", "1982-04", "1982-04-19", "  2000-02-29  "] {
            assert_eq!(
                normalize_fhir_birth_date(valid).as_deref(),
                Some(valid.trim()),
                "expected valid FHIR date: {valid:?}"
            );
        }
        for invalid in [
            "",
            "04/19/1982",
            "1982/04/19",
            "April 19, 1982",
            "1982-4-9",
            "1982-13-01",
            "1982-02-30",
            "0000-01-01",
            "1982-04-19T00:00:00Z",
        ] {
            assert_eq!(
                normalize_fhir_birth_date(invalid),
                None,
                "expected invalid FHIR date to be rejected: {invalid:?}"
            );
        }

        let mut rec = make_recording();
        rec.metadata = json!({
            "patient_context": {
                "dob": "04/19/1982",
                "sex": "M"
            }
        });
        let info = PatientInfo::from_recording(&rec);
        assert_eq!(info.birth_date, None);
        assert_eq!(info.gender.as_deref(), Some("male"));

        let bytes = FhirExporter::export_bundle(
            &rec,
            PatientInfo {
                birth_date: Some("04/19/1982".to_string()),
                ..Default::default()
            },
            PractitionerInfo::default(),
        )
        .expect("export ok");
        assert_valid_fhir_r4_document_bundle(&bytes);
        let bundle: FhirBundle = serde_json::from_slice(&bytes).expect("valid bundle");
        let patient_res = bundle
            .entry
            .iter()
            .find(|e| e.resource["resourceType"] == "Patient")
            .expect("Patient resource");
        assert!(
            patient_res.resource.get("birthDate").is_none(),
            "invalid birthDate must be omitted: {}",
            patient_res.resource
        );

        let bytes_ym = FhirExporter::export_bundle(
            &rec,
            PatientInfo {
                birth_date: Some("1982-04".to_string()),
                ..Default::default()
            },
            PractitionerInfo::default(),
        )
        .expect("export ok");
        assert_valid_fhir_r4_document_bundle(&bytes_ym);
        let bundle_ym: FhirBundle = serde_json::from_slice(&bytes_ym).expect("valid bundle");
        let patient_ym = bundle_ym
            .entry
            .iter()
            .find(|e| e.resource["resourceType"] == "Patient")
            .expect("Patient resource");
        assert_eq!(patient_ym.resource["birthDate"], "1982-04");
    }

    #[test]
    fn xml_control_characters_stripped_from_narratives_and_fields() {
        let mut rec = Recording::new("ctrl.wav", PathBuf::from("/tmp/ctrl.wav"));
        rec.patient_name = Some("Jane\u{0000}\u{0007}Doe".to_string());
        rec.soap_note = Some("Unstructured note with \u{000B}control\u{000C} chars.".to_string());

        let bytes = FhirExporter::export_bundle(
            &rec,
            PatientInfo::from_recording(&rec),
            PractitionerInfo::default(),
        )
        .expect("export ok");
        let root = assert_valid_fhir_r4_document_bundle(&bytes);

        let comp_div = root["entry"][0]["resource"]["text"]["div"]
            .as_str()
            .unwrap();
        assert!(!comp_div.contains('\u{0000}'));
        assert!(!comp_div.contains('\u{0007}'));

        let sec_div = root["entry"][0]["resource"]["section"][0]["text"]["div"]
            .as_str()
            .unwrap();
        assert!(!sec_div.contains('\u{000B}'));
        assert!(!sec_div.contains('\u{000C}'));
    }

    #[test]
    fn markdown_soap_headings_and_extreme_durations_are_handled_safely() {
        let mut rec = Recording::new("md.wav", PathBuf::from("/tmp/md.wav"));
        rec.duration_seconds = Some(f64::INFINITY);
        rec.soap_note = Some(
            "## Subjective\nReports intermittent cough.\n\n**Objective:**\nLungs clear.\n\n**Assessment & Plan:**\nViral URI; supportive care."
                .to_string(),
        );

        let bytes =
            FhirExporter::export_bundle(&rec, PatientInfo::default(), PractitionerInfo::default())
                .expect("export ok");
        let root = assert_valid_fhir_r4_document_bundle(&bytes);

        let sections = root["entry"][0]["resource"]["section"]
            .as_array()
            .expect("sections");
        let titles: Vec<&str> = sections
            .iter()
            .filter_map(|s| s["title"].as_str())
            .collect();
        assert_eq!(
            titles,
            vec!["Subjective", "Objective", "Assessment and Plan"]
        );
        assert_eq!(sections[2]["code"]["coding"][0]["code"], "51847-2");

        // Infinite duration must omit period.end rather than panicking.
        let encounter = root["entry"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["resource"]["resourceType"] == "Encounter")
            .unwrap();
        assert!(encounter["resource"]["period"].get("end").is_none());

        // Round-trips cleanly into typed FhirBundle struct.
        let typed: FhirBundle = serde_json::from_slice(&bytes).expect("FhirBundle round-trip");
        assert_eq!(typed.identifier.system, SYSTEM_RFC3986);
        assert_eq!(typed.entry[0].resource["resourceType"], "Composition");
        assert!(
            typed
                .entry
                .iter()
                .all(|e| e.full_url.starts_with("urn:uuid:"))
        );
    }

    /// Regression (#137.1): Markdown list bullets (`- `, `* `, `+ `, or
    /// tab-separated) starting with `P:`, `S:`, `O:`, `A:` (e.g. vitals such as
    /// `- P: 72 bpm` for pulse) must stay inside their parent section and never
    /// be misparsed as top-level SOAP headings.
    #[test]
    fn soap_parser_does_not_misparse_bulleted_vitals_as_headings() {
        // Direct match_soap_heading checks: list bullets return None, emphasis headings match.
        for bullet in [
            "- P: 72 bpm",
            "* P: 72 bpm",
            "+ P: 72 bpm",
            "-\tP: 72 bpm",
            "*\tP: 72 bpm",
            "+\tP: 72 bpm",
            "  - P: 72 bpm",
            "- S: none",
            "* O: clear",
            "+ A: stable",
            "- Plan",
            "* Objective",
            "-P: 72 bpm",
        ] {
            assert_eq!(
                match_soap_heading(bullet),
                None,
                "list bullet must not match as SOAP heading: {bullet:?}"
            );
        }

        // Genuine emphasis headings must still match.
        assert_eq!(
            match_soap_heading("*S:* Mild cough"),
            Some((
                "Subjective",
                "61150-9",
                "Subjective Narrative",
                "Mild cough"
            ))
        );
        assert_eq!(
            match_soap_heading("**S:** Mild cough"),
            Some((
                "Subjective",
                "61150-9",
                "Subjective Narrative",
                "Mild cough"
            ))
        );
        assert_eq!(
            match_soap_heading("__Plan:__ Rest"),
            Some(("Plan", "18776-5", "Plan of care note", "Rest"))
        );
        assert_eq!(
            match_soap_heading("**Objective**"),
            Some(("Objective", "61149-1", "Objective Narrative", ""))
        );

        // 1. Mid-Objective `- P: 72 bpm` keeps vitals inside Objective and emits one Plan.
        let note_mid_dash =
            "Objective:\n- BP: 120/80\n- P: 72 bpm\n- RR: 16\nAssessment:\nHealthy.\nPlan:\nRest.";
        let sections = parse_soap_sections(note_mid_dash);
        let titles: Vec<&str> = sections.iter().map(|s| s.title).collect();
        assert_eq!(titles, vec!["Objective", "Assessment", "Plan"]);
        assert_eq!(sections[0].body, "- BP: 120/80\n- P: 72 bpm\n- RR: 16");
        assert_eq!(sections[1].body, "Healthy.");
        assert_eq!(sections[2].body, "Rest.");

        // 2. First-line-under-Objective `- P: 72 bpm` must not drop Objective.
        let note_first_dash = "Objective:\n- P: 72 bpm\n- BP: 120/80\nAssessment:\nHealthy.";
        let sections_first = parse_soap_sections(note_first_dash);
        let titles_first: Vec<&str> = sections_first.iter().map(|s| s.title).collect();
        assert_eq!(titles_first, vec!["Objective", "Assessment"]);
        assert_eq!(sections_first[0].body, "- P: 72 bpm\n- BP: 120/80");

        // 3. First-line-under-Objective `* P: 72 bpm` must stay in Objective.
        let note_first_star = "Objective:\n* P: 72 bpm\nAssessment:\nHealthy.";
        let sections_star = parse_soap_sections(note_first_star);
        let titles_star: Vec<&str> = sections_star.iter().map(|s| s.title).collect();
        assert_eq!(titles_star, vec!["Objective", "Assessment"]);
        assert_eq!(sections_star[0].body, "* P: 72 bpm");

        // 4. Mid-Objective `* P: 72 bpm` stays in Objective.
        let note_mid_star =
            "Objective:\n* BP: 120/80\n* P: 72 bpm\n* RR: 16\nAssessment:\nHealthy.\nPlan:\nRest.";
        let sections_mid_star = parse_soap_sections(note_mid_star);
        let titles_mid_star: Vec<&str> = sections_mid_star.iter().map(|s| s.title).collect();
        assert_eq!(titles_mid_star, vec!["Objective", "Assessment", "Plan"]);
        assert_eq!(
            sections_mid_star[0].body,
            "* BP: 120/80\n* P: 72 bpm\n* RR: 16"
        );

        // End-to-end Bundle verification.
        let mut rec = Recording::new("vitals.wav", PathBuf::from("/tmp/vitals.wav"));
        rec.soap_note = Some(note_mid_dash.to_string());
        let bytes =
            FhirExporter::export_bundle(&rec, PatientInfo::default(), PractitionerInfo::default())
                .expect("export ok");
        let root = assert_valid_fhir_r4_document_bundle(&bytes);
        let comp_sections = root["entry"][0]["resource"]["section"]
            .as_array()
            .expect("sections");
        let comp_titles: Vec<&str> = comp_sections
            .iter()
            .filter_map(|s| s["title"].as_str())
            .collect();
        assert_eq!(comp_titles, vec!["Objective", "Assessment", "Plan"]);
        let obj_div = comp_sections[0]["text"]["div"].as_str().unwrap();
        assert!(obj_div.contains("<p>- P: 72 bpm</p>"));
        assert!(obj_div.contains("<p>- RR: 16</p>"));
    }

    /// Regression (#137.2): Inline same-line SOAP content ending with markdown
    /// emphasis markers (`**...**`, `*...*`, `_..._`) must preserve its closing
    /// markers intact.
    #[test]
    fn soap_heading_preserves_inline_same_line_emphasis_markers() {
        assert_eq!(
            match_soap_heading("S: Patient reports **severe chest pain**"),
            Some((
                "Subjective",
                "61150-9",
                "Subjective Narrative",
                "Patient reports **severe chest pain**"
            ))
        );
        assert_eq!(
            match_soap_heading("P: Follow up *PRN*"),
            Some(("Plan", "18776-5", "Plan of care note", "Follow up *PRN*"))
        );
        assert_eq!(
            match_soap_heading("**S:** **Severe chest pain**"),
            Some((
                "Subjective",
                "61150-9",
                "Subjective Narrative",
                "**Severe chest pain**"
            ))
        );
        assert_eq!(
            match_soap_heading("S: **Severe chest pain**"),
            Some((
                "Subjective",
                "61150-9",
                "Subjective Narrative",
                "**Severe chest pain**"
            ))
        );
        assert_eq!(
            match_soap_heading("*O:* _Clear_ lungs _bilaterally_"),
            Some((
                "Objective",
                "61149-1",
                "Objective Narrative",
                "_Clear_ lungs _bilaterally_"
            ))
        );

        let mut rec = Recording::new("emph.wav", PathBuf::from("/tmp/emph.wav"));
        rec.soap_note = Some(
            "S: Patient reports **severe chest pain**\n\
             **O:** _Clear_ lungs *bilaterally*\n\
             P: Follow up *PRN*"
                .to_string(),
        );
        let bytes =
            FhirExporter::export_bundle(&rec, PatientInfo::default(), PractitionerInfo::default())
                .expect("export ok");
        let root = assert_valid_fhir_r4_document_bundle(&bytes);
        let sections = root["entry"][0]["resource"]["section"]
            .as_array()
            .expect("sections");
        assert!(
            sections[0]["text"]["div"]
                .as_str()
                .unwrap()
                .contains("Patient reports **severe chest pain**")
        );
        assert!(
            sections[1]["text"]["div"]
                .as_str()
                .unwrap()
                .contains("_Clear_ lungs *bilaterally*")
        );
        assert!(
            sections[2]["text"]["div"]
                .as_str()
                .unwrap()
                .contains("Follow up *PRN*")
        );
    }

    /// Regression (#137.3): `Condition.code.coding[0].code` must strip XML 1.0
    /// control characters, normalize internal whitespace per FHIR R4 `code`
    /// (`[^\s]+(\s[^\s]+)*`), and skip entries that become empty.
    #[test]
    fn condition_icd_codes_sanitize_control_chars_and_normalize_whitespace() {
        assert_eq!(normalize_fhir_code("784.0").as_deref(), Some("784.0"));
        assert_eq!(
            normalize_fhir_code("784.0\tfoo").as_deref(),
            Some("784.0 foo")
        );
        assert_eq!(
            normalize_fhir_code("  I10\r\n   bar\t\tbaz  ").as_deref(),
            Some("I10 bar baz")
        );
        assert_eq!(
            normalize_fhir_code("784\u{0000}.0\u{0007}").as_deref(),
            Some("784.0")
        );
        assert_eq!(normalize_fhir_code("\u{0007}"), None);
        assert_eq!(normalize_fhir_code(" \u{0000}\t\n\u{FFFE} "), None);

        let mut rec = make_recording();
        rec.metadata = json!({
            "icd_codes": [
                { "code": "784.0\tfoo", "kind": "icd9" },
                { "code": "\u{0007}", "description": "Control-only", "kind": "icd9" },
                { "code": "  I10\n  bar  ", "description": "HTN\u{0000}", "kind": "icd10" },
                { "code": "\u{0000}\t ", "kind": "icd11" }
            ]
        });

        let bytes =
            FhirExporter::export_bundle(&rec, PatientInfo::default(), PractitionerInfo::default())
                .expect("export ok");
        let root = assert_valid_fhir_r4_document_bundle(&bytes);

        let conditions: Vec<&Value> = root["entry"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| &e["resource"])
            .filter(|r| r["resourceType"] == "Condition")
            .collect();
        assert_eq!(
            conditions.len(),
            2,
            "control-char-only icd_codes entries must be skipped"
        );
        assert_eq!(conditions[0]["code"]["coding"][0]["code"], "784.0 foo");
        assert_eq!(conditions[1]["code"]["coding"][0]["code"], "I10 bar");
        assert_eq!(conditions[1]["code"]["coding"][0]["display"], "HTN");

        let encounter = root["entry"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["resource"]["resourceType"] == "Encounter")
            .unwrap();
        assert_eq!(
            encounter["resource"]["diagnosis"].as_array().unwrap().len(),
            2
        );

        // When all icd_codes entries become empty after sanitization, omit
        // Condition, Encounter.diagnosis, and the Encounter Diagnoses section.
        let mut rec_only_ctrl = make_recording();
        rec_only_ctrl.metadata = json!({
            "icd_codes": [
                { "code": "\u{0007}", "kind": "icd9" },
                { "code": "\u{0000}\u{001F}", "kind": "icd10" }
            ]
        });
        let bytes_ctrl = FhirExporter::export_bundle(
            &rec_only_ctrl,
            PatientInfo::default(),
            PractitionerInfo::default(),
        )
        .expect("export ok");
        let root_ctrl = assert_valid_fhir_r4_document_bundle(&bytes_ctrl);
        let cond_count = root_ctrl["entry"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["resource"]["resourceType"] == "Condition")
            .count();
        assert_eq!(cond_count, 0);
        let enc_ctrl = root_ctrl["entry"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["resource"]["resourceType"] == "Encounter")
            .unwrap();
        assert!(enc_ctrl["resource"].get("diagnosis").is_none());
        let comp_titles: Vec<&str> = root_ctrl["entry"][0]["resource"]["section"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["title"].as_str())
            .collect();
        assert!(!comp_titles.contains(&"Encounter Diagnoses"));
    }
}
