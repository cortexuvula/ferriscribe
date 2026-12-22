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
