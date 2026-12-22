//! # medical-export
//!
//! Export clinical documents from FerriScribe [`Recording`]s to PDF, DOCX, and
//! FHIR R4 formats.
//!
//! Each sub-module exposes a stateless `*Exporter` struct with associated
//! functions that take a `&Recording` (from [`medical_core`]) and return
//! `ExportResult<Vec<u8>>` — raw bytes ready to be written to disk or streamed
//! over Tauri IPC.
//!
//! | Module | Format | Backend crate |
//! |--------|--------|---------------|
//! | [`pdf`]  | PDF  | `printpdf` 0.7 |
//! | [`docx`] | DOCX | `docx-rs` 0.4 |
//! | [`fhir`] | FHIR R4 JSON | `serde_json` |
//!
//! See the crate-level [README](../README.md) for an architectural overview,
//! FHIR Bundle layout, and format-specific gotchas.
//!
//! [`Recording`]: medical_core::types::recording::Recording

pub mod docx;
pub mod fhir;
pub mod pdf;

use medical_core::types::recording::Recording;
use thiserror::Error;

/// Identifies the clinical document type being rendered so formatters can
/// apply document-specific styling (for example, bolding `S:`/`O:`/`A:`/`P:`
/// section headings only on SOAP notes — never on letters or referrals where
/// `P:` may be a phone number or `A:` an address).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentKind {
    /// Structured SOAP clinical note (`S:`, `O:`, `A:`, `P:` headings).
    Soap,
    /// Specialist referral letter.
    Referral,
    /// Patient or third-party letter.
    Letter,
    /// Brief clinical synopsis.
    Synopsis,
    /// Peer-to-peer discussion note.
    PeerDiscussion,
    /// Unclassified plain-text document (no SOAP header styling).
    Generic,
}

impl DocumentKind {
    /// Whether `S:`, `O:`, `A:`, and `P:` line prefixes should receive SOAP
    /// section header styling.
    #[must_use]
    pub const fn apply_soap_headers(self) -> bool {
        matches!(self, Self::Soap)
    }
}

/// Format a recording's creation timestamp as a local calendar date (`YYYY-MM-DD`).
///
/// Converting `created_at` (UTC) to [`chrono::Local`] ensures evening clinics
/// show the same calendar date in the export header as in the letter body.
pub(crate) fn local_export_date(recording: &Recording) -> String {
    recording
        .created_at
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d")
        .to_string()
}

/// Extract a non-empty trimmed patient name from a recording, if present.
pub fn patient_name(recording: &Recording) -> Option<&str> {
    recording
        .patient_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// One persisted billing code read from `recordings.metadata["icd_codes"]`.
///
/// Mirrors the backend's `ExtractedIcdCode` wire shape (`{ code, description, kind }`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportIcdCode {
    /// Bare ICD code (e.g. `"847.2"`, `"I10"`).
    pub code: String,
    /// Optional human-readable description.
    pub description: Option<String>,
    /// Normalized ICD revision (`"icd9"`, `"icd10"`, or `"icd11"`).
    pub kind: String,
}

/// Extract validated, deduplicated billing codes from `recording.metadata["icd_codes"]`.
///
/// Malformed entries are ignored so corrupted metadata never breaks export.
/// Legacy entries omitting `kind` default to `"icd9"` (BC MSP default).
pub fn icd_codes(recording: &Recording) -> Vec<ExportIcdCode> {
    let Some(arr) = recording
        .metadata
        .get("icd_codes")
        .and_then(|v| v.as_array())
    else {
        return Vec::new();
    };

    let mut out: Vec<ExportIcdCode> = Vec::new();
    for entry in arr {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let Some(code) = obj
            .get("code")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let description = match obj.get("description") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }
            Some(_) => continue,
        };
        let kind = match obj.get("kind") {
            None | Some(serde_json::Value::Null) => "icd9".to_string(),
            Some(serde_json::Value::String(k)) => match k.trim().to_ascii_lowercase().as_str() {
                "icd9" => "icd9".to_string(),
                "icd10" => "icd10".to_string(),
                "icd11" => "icd11".to_string(),
                _ => continue,
            },
            Some(_) => continue,
        };

        if let Some(existing) = out
            .iter_mut()
            .find(|e| e.kind == kind && e.code.eq_ignore_ascii_case(code))
        {
            if existing.description.is_none() && description.is_some() {
                existing.description = description;
            }
        } else {
            out.push(ExportIcdCode {
                code: code.to_string(),
                description,
                kind,
            });
        }
    }
    out
}

/// Section heading for a non-empty list of billing codes on SOAP exports.
pub(crate) fn billing_codes_heading(codes: &[ExportIcdCode]) -> &'static str {
    let Some(first) = codes.first() else {
        return "Billing Codes (ICD-9)";
    };
    if codes.iter().all(|c| c.kind == first.kind) {
        match first.kind.as_str() {
            "icd10" => "Billing Codes (ICD-10)",
            "icd11" => "Billing Codes (ICD-11)",
            _ => "Billing Codes (ICD-9)",
        }
    } else {
        "Billing Codes"
    }
}

/// Whether a list of billing codes contains more than one ICD revision.
pub(crate) fn has_mixed_icd_kinds(codes: &[ExportIcdCode]) -> bool {
    let Some(first) = codes.first() else {
        return false;
    };
    codes.iter().any(|c| c.kind != first.kind)
}

/// Format a single billing code bullet line for PDF/DOCX rendering.
pub(crate) fn format_billing_code_line(code: &ExportIcdCode, mixed_kinds: bool) -> String {
    let kind_label = match code.kind.as_str() {
        "icd10" => "ICD-10",
        "icd11" => "ICD-11",
        _ => "ICD-9",
    };
    match (mixed_kinds, code.description.as_deref()) {
        (true, Some(desc)) => format!("- {} ({}) — {}", code.code, kind_label, desc),
        (true, None) => format!("- {} ({})", code.code, kind_label),
        (false, Some(desc)) => format!("- {} — {}", code.code, desc),
        (false, None) => format!("- {}", code.code),
    }
}

/// Extract the stored synopsis from a recording's metadata.
///
/// The synopsis is generated from the SOAP note and persisted as a plain
/// string under `metadata.synopsis` (there is no dedicated column — see
/// `generate_synopsis`). Shared by the PDF and DOCX exporters so both read
/// the same source of truth.
pub fn synopsis_text(recording: &Recording) -> Option<&str> {
    recording
        .metadata
        .get("synopsis")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
}

/// Errors that can occur during document export.
///
/// Each variant wraps a human-readable description produced by the underlying
/// library (`printpdf`, `docx-rs`, `serde_json`) — document *content* is never
/// included, in keeping with the project's no-PHI-in-logs rule.
#[derive(Debug, Error)]
pub enum ExportError {
    /// A PDF generation error from `printpdf`.
    #[error("PDF export error: {0}")]
    Pdf(String),
    /// A DOCX generation error from `docx-rs`.
    #[error("DOCX export error: {0}")]
    Docx(String),
    /// A FHIR serialisation error.
    #[error("FHIR export error: {0}")]
    Fhir(String),
    /// A general I/O error (unused by the crate itself but available to callers).
    #[error("IO error: {0}")]
    Io(String),
}

/// Convenience result type used throughout the crate.
pub type ExportResult<T> = Result<T, ExportError>;
