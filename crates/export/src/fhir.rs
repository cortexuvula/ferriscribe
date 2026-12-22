//! FHIR R4 document export.
//!
//! Produces [FHIR R4](https://hl7.org/fhir/R4/) **document Bundles** as
//! pretty-printed JSON. A Bundle always includes `Patient`, `Practitioner`, and
//! `Encounter` resources, plus `DocumentReference` resources for the SOAP note
//! (LOINC 11506-3) and transcript (LOINC 11488-4) when present.
//!
//! Document text is base64-encoded (RFC 4648, standard alphabet with padding)
//! inside [`Attachment.data`][att] fields, as required by the FHIR spec.
//!
//! [att]: https://hl7.org/fhir/R4/datatypes.html#Attachment
//!
//! > **Note:** the crate produces structurally valid FHIR JSON but does *not*
//! > run a FHIR conformance validator. Resource IDs are random UUIDs and are
//! > not stable across repeated exports of the same recording.

use base64::Engine;
use chrono::Utc;
use medical_core::types::recording::Recording;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{ExportError, ExportResult, icd_codes, patient_name as recording_patient_name};

// ── Data structures ──────────────────────────────────────────────────────────

/// A FHIR R4 [`Bundle`](https://hl7.org/fhir/R4/bundle.html) of type
/// `"document"`.
///
/// Serialises to / deserialises from standard FHIR JSON with `resourceType`,
/// `id`, `type`, `timestamp`, and `entry` fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FhirBundle {
    /// Always `"Bundle"`.
    #[serde(rename = "resourceType")]
    pub resource_type: String,
    /// UUID assigned at export time.
    pub id: String,
    /// Always `"document"` for this exporter.
    #[serde(rename = "type")]
    pub bundle_type: String,
    /// RFC 3339 timestamp of when the bundle was generated.
    pub timestamp: String,
    /// Ordered list of resources in the bundle.
    pub entry: Vec<BundleEntry>,
}

/// A single [`entry`](https://hl7.org/fhir/R4/bundle-definitions.html#Bundle.entry)
/// inside a FHIR Bundle, wrapping an arbitrary FHIR resource as a JSON value.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleEntry {
    /// The FHIR resource (Patient, Practitioner, Encounter, DocumentReference, …).
    pub resource: Value,
}

/// Optional patient demographics merged into the `Patient` resource.
///
/// Any `None` field is omitted from the FHIR output. `name` falls back to
/// [`Recording::patient_name`] if not supplied.
#[derive(Debug, Clone, Default)]
pub struct PatientInfo {
    /// Patient display name (falls back to `Recording.patient_name`).
    pub name: Option<String>,
    /// Date of birth in `YYYY-MM-DD` format.
    pub birth_date: Option<String>,
    /// Administrative gender (`male`, `female`, `other`, `unknown`).
    pub gender: Option<String>,
    /// External patient identifier (e.g. MRN).
    pub identifier: Option<String>,
}

fn non_empty_metadata_str(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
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
/// Any `None` field is omitted from the FHIR output.
#[derive(Debug, Clone, Default)]
pub struct PractitionerInfo {
    /// Practitioner display name.
    pub name: Option<String>,
    /// External practitioner identifier (e.g. NPI).
    pub identifier: Option<String>,
    /// Clinical specialty, emitted as a `qualification`.
    pub specialty: Option<String>,
}

// ── Helper ───────────────────────────────────────────────────────────────────

/// Base64-encodes a UTF-8 string using the standard alphabet (RFC 4648, with
/// padding) — the encoding required by FHIR `Attachment.data`.
pub fn base64_encode(text: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(text.as_bytes())
}

// ── Exporter ─────────────────────────────────────────────────────────────────

/// Stateless FHIR R4 exporter.
///
/// All methods are associated functions — construction is unnecessary.
///
/// # Errors
///
/// Returns [`ExportError::Fhir`] if JSON serialisation fails (should not happen
/// in practice since inputs are always serialisable primitives).
pub struct FhirExporter;

impl FhirExporter {
    /// Builds a full FHIR R4 document Bundle from a recording.
    ///
    /// The bundle always contains `Patient`, `Practitioner`, and `Encounter`
    /// resources. Conditional resources:
    ///
    /// - **`DocumentReference` (LOINC 11506-3)** — added when
    ///   `recording.soap_note` is present ("Progress note").
    /// - **`DocumentReference` (LOINC 11488-4)** — added when
    ///   `recording.transcript` is present ("Consultation note").
    ///
    /// Resource IDs are freshly generated UUIDs; the encounter period starts
    /// at `recording.created_at`.
    pub fn export_bundle(
        recording: &Recording,
        patient: PatientInfo,
        practitioner: PractitionerInfo,
    ) -> ExportResult<Vec<u8>> {
        let now = Utc::now().to_rfc3339();
        let bundle_id = Uuid::new_v4().to_string();

        let patient_id = Uuid::new_v4().to_string();
        let practitioner_id = Uuid::new_v4().to_string();
        let encounter_id = Uuid::new_v4().to_string();

        let mut entries: Vec<BundleEntry> = Vec::new();

        // ── Patient ──────────────────────────────────────────────────────────
        let patient_name = patient
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| recording_patient_name(recording).map(str::to_string))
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
        if let Some(g) = patient
            .gender
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            patient_resource["gender"] = json!(g);
        }
        if let Some(ident) = patient
            .identifier
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            patient_resource["identifier"] = json!([{ "value": ident }]);
        }

        entries.push(BundleEntry {
            resource: patient_resource,
        });

        // ── Practitioner ─────────────────────────────────────────────────────
        let prac_name = practitioner
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| "Unknown".to_string());
        let mut prac_resource = json!({
            "resourceType": "Practitioner",
            "id": practitioner_id,
            "name": [{ "text": prac_name }]
        });

        if let Some(ident) = practitioner
            .identifier
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            prac_resource["identifier"] = json!([{ "value": ident }]);
        }
        if let Some(spec) = practitioner
            .specialty
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            prac_resource["qualification"] = json!([{
                "code": { "text": spec }
            }]);
        }

        entries.push(BundleEntry {
            resource: prac_resource,
        });

        // ── Billing / Diagnosis Conditions (from metadata.icd_codes) ─────────
        let codes = icd_codes(recording);
        let mut condition_entries: Vec<BundleEntry> = Vec::with_capacity(codes.len());
        let mut encounter_diagnoses: Vec<Value> = Vec::with_capacity(codes.len());
        let recorded_at = recording.created_at.to_rfc3339();
        for code in &codes {
            let condition_id = Uuid::new_v4().to_string();
            let system = match code.kind.as_str() {
                "icd10" => "http://hl7.org/fhir/sid/icd-10-cm",
                "icd11" => "http://id.who.int/icd/release/11/mms",
                _ => "http://hl7.org/fhir/sid/icd-9-cm",
            };
            let mut coding = json!({
                "system": system,
                "code": code.code,
            });
            if let Some(desc) = &code.description {
                coding["display"] = json!(desc);
            }
            let mut cond_code = json!({ "coding": [coding] });
            if let Some(desc) = &code.description {
                cond_code["text"] = json!(desc);
            }
            condition_entries.push(BundleEntry {
                resource: json!({
                    "resourceType": "Condition",
                    "id": condition_id,
                    "clinicalStatus": {
                        "coding": [{
                            "system": "http://terminology.hl7.org/CodeSystem/condition-clinical",
                            "code": "active"
                        }]
                    },
                    "category": [{
                        "coding": [{
                            "system": "http://terminology.hl7.org/CodeSystem/condition-category",
                            "code": "encounter-diagnosis",
                            "display": "Encounter Diagnosis"
                        }]
                    }],
                    "code": cond_code,
                    "subject": { "reference": format!("Patient/{patient_id}") },
                    "encounter": { "reference": format!("Encounter/{encounter_id}") },
                    "recordedDate": recorded_at,
                }),
            });
            encounter_diagnoses.push(json!({
                "condition": { "reference": format!("Condition/{condition_id}") }
            }));
        }

        // ── Encounter ────────────────────────────────────────────────────────
        let mut encounter_resource = json!({
            "resourceType": "Encounter",
            "id": encounter_id,
            "status": "finished",
            "class": {
                "system": "http://terminology.hl7.org/CodeSystem/v3-ActCode",
                "code": "AMB",
                "display": "ambulatory"
            },
            "subject": { "reference": format!("Patient/{}", patient_id) },
            "participant": [{
                "individual": { "reference": format!("Practitioner/{}", practitioner_id) }
            }],
            "period": { "start": recorded_at }
        });
        if !encounter_diagnoses.is_empty() {
            encounter_resource["diagnosis"] = Value::Array(encounter_diagnoses);
        }
        entries.push(BundleEntry {
            resource: encounter_resource,
        });
        entries.extend(condition_entries);

        // ── SOAP DocumentReference (LOINC 11506-3) ───────────────────────────
        if let Some(soap) = recording
            .soap_note
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            let doc_ref = Self::build_document_reference(
                &patient_id,
                "Progress note",
                "11506-3",
                soap,
                &recorded_at,
            );
            entries.push(BundleEntry { resource: doc_ref });
        }

        // ── Transcript DocumentReference (LOINC 11488-4) ────────────────────
        if let Some(transcript) = recording
            .transcript
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            let doc_ref = Self::build_document_reference(
                &patient_id,
                "Consultation note",
                "11488-4",
                transcript,
                &recorded_at,
            );
            entries.push(BundleEntry { resource: doc_ref });
        }

        // ── Bundle ───────────────────────────────────────────────────────────
        let bundle = FhirBundle {
            resource_type: "Bundle".to_string(),
            id: bundle_id,
            bundle_type: "document".to_string(),
            timestamp: now,
            entry: entries,
        };

        serde_json::to_vec_pretty(&bundle)
            .map_err(|e| ExportError::Fhir(format!("JSON serialization failed: {e}")))
    }

    /// Exports a standalone FHIR `DocumentReference` (not wrapped in a Bundle).
    ///
    /// Uses the SOAP note if present, otherwise falls back to the transcript.
    /// The LOINC code is hard-coded to `11506-3` ("Progress note").
    ///
    /// This is useful for simpler integrations that do not need a full Bundle.
    pub fn export_document_reference(recording: &Recording, title: &str) -> ExportResult<Vec<u8>> {
        let content = recording
            .soap_note
            .as_deref()
            .or(recording.transcript.as_deref())
            .unwrap_or("");

        let doc_ref = Self::build_document_reference(
            &Uuid::new_v4().to_string(),
            title,
            "11506-3",
            content,
            &recording.created_at.to_rfc3339(),
        );

        serde_json::to_vec_pretty(&doc_ref)
            .map_err(|e| ExportError::Fhir(format!("JSON serialization failed: {e}")))
    }

    // ── Private helpers ───────────────────────────────────────────────────────

    fn build_document_reference(
        patient_id: &str,
        title: &str,
        loinc_code: &str,
        content: &str,
        date: &str,
    ) -> Value {
        let encoded = base64_encode(content);
        json!({
            "resourceType": "DocumentReference",
            "id": Uuid::new_v4().to_string(),
            "status": "current",
            "type": {
                "coding": [{
                    "system": "http://loinc.org",
                    "code": loinc_code,
                    "display": title
                }]
            },
            "subject": { "reference": format!("Patient/{}", patient_id) },
            "date": date,
            "content": [{
                "attachment": {
                    "contentType": "text/plain",
                    "data": encoded,
                    "title": title
                }
            }]
        })
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use medical_core::types::recording::Recording;

    fn make_recording() -> Recording {
        let mut r = Recording::new("test.wav", PathBuf::from("/tmp/test.wav"));
        r.soap_note = Some("S: patient complains\nO: normal\nA: healthy\nP: rest".to_string());
        r.transcript = Some("Doctor: how are you? Patient: fine.".to_string());
        r.patient_name = Some("Jane Doe".to_string());
        r
    }

    #[test]
    fn export_bundle_valid_json() {
        let recording = make_recording();
        let bytes = FhirExporter::export_bundle(
            &recording,
            PatientInfo::default(),
            PractitionerInfo::default(),
        )
        .unwrap();

        let json: Value = serde_json::from_slice(&bytes).expect("valid JSON");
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
        assert_eq!(json["resourceType"], "DocumentReference");
        assert_eq!(json["status"], "current");
    }

    #[test]
    fn recording_without_soap_still_exports() {
        let mut recording = Recording::new("empty.wav", PathBuf::from("/tmp/empty.wav"));
        recording.transcript = Some("Some transcript".to_string());
        // No soap_note set

        let bytes = FhirExporter::export_bundle(
            &recording,
            PatientInfo::default(),
            PractitionerInfo::default(),
        )
        .unwrap();

        let bundle: FhirBundle = serde_json::from_slice(&bytes).unwrap();

        // Should have Patient, Practitioner, Encounter (no SOAP doc ref)
        let soap_doc_ref = bundle.entry.iter().any(|e| {
            e.resource["resourceType"] == "DocumentReference"
                && e.resource["type"]["coding"][0]["code"] == "11506-3"
        });
        assert!(!soap_doc_ref, "SOAP doc ref should not be present");

        // But transcript doc ref should be present
        let transcript_doc_ref = bundle.entry.iter().any(|e| {
            e.resource["resourceType"] == "DocumentReference"
                && e.resource["type"]["coding"][0]["code"] == "11488-4"
        });
        assert!(transcript_doc_ref, "Transcript doc ref should be present");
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

        // Falls back to metadata.patient_context.patient_name when recording.patient_name is absent.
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
        assert_eq!(
            conditions[0]["code"]["coding"][0]["system"],
            "http://hl7.org/fhir/sid/icd-9-cm"
        );
        assert_eq!(conditions[0]["code"]["coding"][0]["code"], "784.0");
        assert_eq!(conditions[0]["code"]["coding"][0]["display"], "Headache");
        assert_eq!(
            conditions[1]["code"]["coding"][0]["system"],
            "http://hl7.org/fhir/sid/icd-10-cm"
        );
        assert_eq!(
            conditions[2]["code"]["coding"][0]["system"],
            "http://id.who.int/icd/release/11/mms"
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

        // `from_recording` drops non-ISO metadata DOB.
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

        // Direct `export_bundle` also omits an invalid `PatientInfo.birth_date`.
        let bytes = FhirExporter::export_bundle(
            &rec,
            PatientInfo {
                birth_date: Some("04/19/1982".to_string()),
                ..Default::default()
            },
            PractitionerInfo::default(),
        )
        .expect("export ok");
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

        // Partial ISO precision (`YYYY-MM`) is accepted and emitted.
        let bytes_ym = FhirExporter::export_bundle(
            &rec,
            PatientInfo {
                birth_date: Some("1982-04".to_string()),
                ..Default::default()
            },
            PractitionerInfo::default(),
        )
        .expect("export ok");
        let bundle_ym: FhirBundle = serde_json::from_slice(&bytes_ym).expect("valid bundle");
        let patient_ym = bundle_ym
            .entry
            .iter()
            .find(|e| e.resource["resourceType"] == "Patient")
            .expect("Patient resource");
        assert_eq!(patient_ym.resource["birthDate"], "1982-04");
    }
}
