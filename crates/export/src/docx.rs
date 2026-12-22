//! DOCX (Office Open XML) document export using
//! [docx-rs](https://docs.rs/docx-rs/0.4).
//!
//! Produces `.docx` files (which are ZIP archives — magic bytes `PK`) with a
//! simple hard-coded layout: title, date, and body. SOAP section headers are
//! rendered in bold only for [`DocumentKind::Soap`] documents. XML-1.0-illegal
//! C0 control characters are stripped before serialisation so Word and
//! LibreOffice always open the generated file cleanly.

use std::io::Cursor;

use docx_rs::*;
use medical_core::types::recording::Recording;

use crate::{
    DocumentKind, ExportError, ExportIcdCode, ExportResult, billing_codes_heading,
    format_billing_code_line, has_mixed_icd_kinds, icd_codes, local_export_date, patient_name,
};

// ── Exporter ─────────────────────────────────────────────────────────────────

/// Stateless DOCX exporter.
///
/// All methods are associated functions — construction is unnecessary.
///
/// # Errors
///
/// Returns [`ExportError::Docx`] when the recording is missing the required
/// content (e.g. no SOAP note or whitespace-only text for
/// [`export_soap`](Self::export_soap)) or when `docx-rs` fails during packing.
pub struct DocxExporter;

impl DocxExporter {
    /// Exports the SOAP note from a recording as a DOCX document.
    ///
    /// The SOAP text is rendered with bold section headers (`S:`, `O:`, `A:`,
    /// `P:`) and the recording's local date right-aligned beneath the title.
    ///
    /// # Errors
    ///
    /// Returns [`ExportError::Docx`] if `recording.soap_note` is `None` or
    /// empty/whitespace-only.
    pub fn export_soap(recording: &Recording) -> ExportResult<Vec<u8>> {
        let soap = recording
            .soap_note
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| ExportError::Docx("Recording has no SOAP note".to_string()))?;
        let date = local_export_date(recording);
        let codes = icd_codes(recording);
        render_document_full(
            "SOAP Note",
            soap,
            &date,
            DocumentKind::Soap,
            patient_name(recording),
            &codes,
        )
    }

    /// Exports the referral letter from a recording as a DOCX document.
    ///
    /// # Errors
    ///
    /// Returns [`ExportError::Docx`] if `recording.referral` is `None` or
    /// empty/whitespace-only.
    pub fn export_referral(recording: &Recording) -> ExportResult<Vec<u8>> {
        let referral = recording
            .referral
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| ExportError::Docx("Recording has no referral letter".to_string()))?;
        let date = local_export_date(recording);
        render_document_full(
            "Referral Letter",
            referral,
            &date,
            DocumentKind::Referral,
            patient_name(recording),
            &[],
        )
    }

    /// Exports the general patient letter from a recording as a DOCX document.
    ///
    /// # Errors
    ///
    /// Returns [`ExportError::Docx`] if `recording.letter` is `None` or
    /// empty/whitespace-only.
    pub fn export_letter(recording: &Recording) -> ExportResult<Vec<u8>> {
        let letter = recording
            .letter
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| ExportError::Docx("Recording has no letter".to_string()))?;
        let date = local_export_date(recording);
        render_document_full(
            "Letter",
            letter,
            &date,
            DocumentKind::Letter,
            patient_name(recording),
            &[],
        )
    }

    /// Exports the synopsis from a recording's metadata as a DOCX document.
    ///
    /// The synopsis has no dedicated column; it is stored under
    /// `metadata.synopsis` by `generate_synopsis`.
    ///
    /// # Errors
    ///
    /// Returns [`ExportError::Docx`] if the metadata carries no synopsis or it
    /// is empty/whitespace-only.
    pub fn export_synopsis(recording: &Recording) -> ExportResult<Vec<u8>> {
        let synopsis = crate::synopsis_text(recording)
            .ok_or_else(|| ExportError::Docx("Recording has no synopsis".to_string()))?;
        let date = local_export_date(recording);
        render_document_full(
            "Synopsis",
            synopsis,
            &date,
            DocumentKind::Synopsis,
            patient_name(recording),
            &[],
        )
    }

    /// Exports the peer-to-peer discussion note as a DOCX document.
    ///
    /// # Errors
    ///
    /// Returns [`ExportError::Docx`] if `recording.peer_discussion` is `None`
    /// or empty/whitespace-only.
    pub fn export_peer_discussion(recording: &Recording) -> ExportResult<Vec<u8>> {
        let discussion = recording
            .peer_discussion
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                ExportError::Docx("Recording has no peer discussion note".to_string())
            })?;
        let date = local_export_date(recording);
        render_document_full(
            "Peer Discussion",
            discussion,
            &date,
            DocumentKind::PeerDiscussion,
            patient_name(recording),
            &[],
        )
    }
}

// ── Text sanitization ────────────────────────────────────────────────────────

/// Strip XML 1.0-illegal control characters and normalize line endings.
///
/// XML 1.0 (§2.2) forbids C0 control characters other than `\t` (0x09),
/// `\n` (0x0A), and `\r` (0x0D), as well as `U+FFFE` and `U+FFFF`. Microsoft
/// Word and LibreOffice refuse to open `.docx` files whose `word/document.xml`
/// contains raw NUL, VT, FF, BEL, ESC, etc.
///
/// Line endings `\r\n` and bare `\r` are normalized to `\n`.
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
            '\u{0000}'..='\u{001F}' | '\u{FFFE}' | '\u{FFFF}' => {
                // Illegal in XML 1.0 — strip silently.
            }
            _ => out.push(c),
        }
    }
    out
}

/// Sanitize a single-line header field (`title` or `date`) for XML 1.0 by
/// stripping illegal control characters and collapsing any line breaks to
/// spaces.
fn sanitize_xml_single_line(input: &str) -> String {
    sanitize_xml_text(input).replace('\n', " ")
}

// ── Renderer ─────────────────────────────────────────────────────────────────

/// SOAP section header prefixes that should be rendered in bold (only for
/// [`DocumentKind::Soap`]).
const SOAP_HEADERS: &[&str] = &["S:", "O:", "A:", "P:"];

/// Renders a generic DOCX document with a title, date, and line-by-line body.
///
/// Equivalent to [`render_document_with_kind`] with [`DocumentKind::Generic`]
/// (no SOAP `S:`/`O:`/`A:`/`P:` section header styling).
///
/// # Errors
///
/// Returns [`ExportError::Docx`] if `body` is empty/whitespace-only or the
/// DOCX cannot be packed to bytes.
pub fn render_document(title: &str, body: &str, date: &str) -> ExportResult<Vec<u8>> {
    render_document_with_kind(title, body, date, DocumentKind::Generic)
}

/// Renders a DOCX document with a title, date, and line-by-line body styled
/// according to `kind`.
///
/// # Layout
///
/// - **Title**: centred, bold, size 32 half-points (16 pt).
/// - **Date**: right-aligned, gray `#888888`, size 20 half-points (10 pt).
/// - **Body**: one paragraph per line. When `kind` is [`DocumentKind::Soap`],
///   lines starting with `S:`, `O:`, `A:`, or `P:` are bold at size 24
///   (12 pt); all other lines (and all lines in non-SOAP documents) are
///   regular at size 22 (11 pt).
///
/// The resulting `Docx` is packed into a byte buffer via
/// [`Docx::build().pack(...)`](docx_rs::Docx).
///
/// # Errors
///
/// Returns [`ExportError::Docx`] if `body` is empty/whitespace-only (including
/// after stripping XML-illegal control characters) or the DOCX cannot be
/// packed to bytes.
pub fn render_document_with_kind(
    title: &str,
    body: &str,
    date: &str,
    kind: DocumentKind,
) -> ExportResult<Vec<u8>> {
    render_document_full(title, body, date, kind, None, &[])
}

fn render_document_full(
    title: &str,
    body: &str,
    date: &str,
    kind: DocumentKind,
    patient: Option<&str>,
    billing_codes: &[ExportIcdCode],
) -> ExportResult<Vec<u8>> {
    let clean_body = sanitize_xml_text(body);
    if clean_body.trim().is_empty() {
        return Err(ExportError::Docx("Document body is empty".to_string()));
    }
    let clean_title = sanitize_xml_single_line(title);
    let clean_date = sanitize_xml_single_line(date);
    let clean_patient = patient
        .map(sanitize_xml_single_line)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let apply_soap_headers = kind.apply_soap_headers();

    let mut docx = Docx::new();

    // ── Title ────────────────────────────────────────────────────────────────
    docx = docx.add_paragraph(
        Paragraph::new()
            .add_run(Run::new().add_text(clean_title).bold().size(32))
            .align(AlignmentType::Center),
    );

    // ── Date ─────────────────────────────────────────────────────────────────
    docx = docx.add_paragraph(
        Paragraph::new()
            .add_run(Run::new().add_text(clean_date).size(20).color("888888"))
            .align(AlignmentType::Right),
    );

    // ── Patient header (optional) ────────────────────────────────────────────
    if let Some(patient_name) = clean_patient {
        docx = docx.add_paragraph(
            Paragraph::new()
                .add_run(Run::new().add_text("Patient: ").bold().size(22))
                .add_run(Run::new().add_text(patient_name).size(22)),
        );
    }

    // ── Body ─────────────────────────────────────────────────────────────────
    for line in clean_body.lines() {
        let is_header = apply_soap_headers && SOAP_HEADERS.iter().any(|&h| line.starts_with(h));
        let para = if is_header {
            Paragraph::new().add_run(Run::new().add_text(line).bold().size(24))
        } else {
            Paragraph::new().add_run(Run::new().add_text(line).size(22))
        };
        docx = docx.add_paragraph(para);
    }

    // ── Billing Codes (SOAP only, when persisted in metadata.icd_codes) ──────
    if !billing_codes.is_empty() {
        let heading = billing_codes_heading(billing_codes);
        let mixed = has_mixed_icd_kinds(billing_codes);
        docx = docx.add_paragraph(Paragraph::new());
        docx = docx
            .add_paragraph(Paragraph::new().add_run(Run::new().add_text(heading).bold().size(24)));
        for code in billing_codes {
            let line = sanitize_xml_single_line(&format_billing_code_line(code, mixed));
            docx = docx.add_paragraph(Paragraph::new().add_run(Run::new().add_text(line).size(22)));
        }
    }

    // ── Pack to bytes ────────────────────────────────────────────────────────
    let mut buf: Vec<u8> = Vec::new();
    docx.build()
        .pack(Cursor::new(&mut buf))
        .map_err(|e| ExportError::Docx(format!("DOCX pack error: {e}")))?;

    Ok(buf)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use chrono::{Local, TimeZone, Utc};
    use medical_core::types::recording::Recording;

    use super::*;

    fn recording_with_soap() -> Recording {
        let mut r = Recording::new("visit.wav", PathBuf::from("/tmp/visit.wav"));
        r.soap_note = Some(
            "S: Patient reports headache\nO: BP 120/80\nA: Tension headache\nP: Ibuprofen 400mg"
                .to_string(),
        );
        r
    }

    /// Parse generated DOCX bytes and return `(text, is_bold, size)`
    /// for every paragraph in the document.
    fn inspect_docx_paragraphs(bytes: &[u8]) -> Vec<(String, bool, Option<Sz>)> {
        let doc = read_docx(bytes).expect("generated DOCX must parse cleanly as valid OOXML");
        let mut out = Vec::new();
        for child in doc.document.children {
            if let DocumentChild::Paragraph(p) = child {
                let mut text = String::new();
                let mut bold = false;
                let mut size = None;
                for pchild in p.children {
                    if let ParagraphChild::Run(run) = pchild {
                        if run.run_property.bold.is_some() {
                            bold = true;
                        }
                        if let Some(sz) = run.run_property.sz {
                            size = Some(sz);
                        }
                        for rchild in run.children {
                            if let RunChild::Text(t) = rchild {
                                text.push_str(&t.text);
                            }
                        }
                    }
                }
                out.push((text, bold, size));
            }
        }
        out
    }

    #[test]
    fn export_soap_produces_docx() {
        let recording = recording_with_soap();
        let bytes = DocxExporter::export_soap(&recording).expect("export OK");
        assert!(!bytes.is_empty());
        // DOCX files are ZIP archives — they start with the PK magic bytes (0x50 0x4B)
        assert!(
            bytes.starts_with(&[0x50, 0x4B]),
            "not a valid DOCX/ZIP (no PK magic)"
        );
        let paras = inspect_docx_paragraphs(&bytes);
        // Title + Date + 4 SOAP lines
        assert_eq!(paras.len(), 6);
        assert!(paras[2].1, "SOAP S: line must be bold");
        assert_eq!(
            paras[2].2,
            Some(Sz::new(24)),
            "SOAP S: line must be size 24"
        );
    }

    #[test]
    fn export_without_note_errors() {
        let recording = Recording::new("empty.wav", PathBuf::from("/tmp/empty.wav"));
        let result = DocxExporter::export_soap(&recording);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("SOAP note"));
    }

    #[test]
    fn export_referral_without_referral_errors() {
        let recording = Recording::new("empty.wav", PathBuf::from("/tmp/empty.wav"));
        let result = DocxExporter::export_referral(&recording);
        assert!(result.is_err());
    }

    #[test]
    fn export_letter_without_letter_errors() {
        let recording = Recording::new("empty.wav", PathBuf::from("/tmp/empty.wav"));
        let result = DocxExporter::export_letter(&recording);
        assert!(result.is_err());
    }

    #[test]
    fn export_rejects_empty_and_whitespace_only_bodies() {
        for blank in ["", "   ", "\n\t\r\n", "\x00\x0B\x0C  "] {
            let mut rec = Recording::new("blank.wav", PathBuf::from("/tmp/blank.wav"));
            rec.soap_note = Some(blank.to_string());
            rec.referral = Some(blank.to_string());
            rec.letter = Some(blank.to_string());
            rec.peer_discussion = Some(blank.to_string());
            rec.metadata = serde_json::json!({ "synopsis": blank });

            assert!(DocxExporter::export_soap(&rec).is_err());
            assert!(DocxExporter::export_referral(&rec).is_err());
            assert!(DocxExporter::export_letter(&rec).is_err());
            assert!(DocxExporter::export_peer_discussion(&rec).is_err());
            assert!(DocxExporter::export_synopsis(&rec).is_err());
            assert!(render_document("Letter", blank, "2026-05-01").is_err());
        }
    }

    #[test]
    fn export_synopsis_produces_docx() {
        // The synopsis lives in metadata (no dedicated column) — mirror what
        // generate_synopsis persists.
        let mut rec = Recording::new("visit.wav", PathBuf::from("/tmp/visit.wav"));
        rec.metadata = serde_json::json!({ "synopsis": "Brief synopsis: tension headache." });
        let bytes = DocxExporter::export_synopsis(&rec).expect("export OK");
        assert!(bytes.starts_with(&[0x50, 0x4B]), "not a valid DOCX/ZIP");
    }

    #[test]
    fn export_synopsis_without_synopsis_errors() {
        let recording = Recording::new("empty.wav", PathBuf::from("/tmp/empty.wav"));
        let result = DocxExporter::export_synopsis(&recording);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("synopsis"));
    }

    #[test]
    fn export_synopsis_ignores_empty_string() {
        // An empty-string synopsis must be treated as absent, not exported
        // as a blank document.
        let mut rec = Recording::new("empty.wav", PathBuf::from("/tmp/empty.wav"));
        rec.metadata = serde_json::json!({ "synopsis": "" });
        let result = DocxExporter::export_synopsis(&rec);
        assert!(result.is_err());
    }

    #[test]
    fn export_peer_discussion_produces_docx() {
        let mut rec = Recording::new("visit.wav", PathBuf::from("/tmp/visit.wav"));
        rec.peer_discussion = Some("Discussion: recommend MRI to rule out pathology.".to_string());
        let bytes = DocxExporter::export_peer_discussion(&rec).expect("export OK");
        assert!(bytes.starts_with(&[0x50, 0x4B]), "not a valid DOCX/ZIP");
    }

    #[test]
    fn export_peer_discussion_without_note_errors() {
        let recording = Recording::new("empty.wav", PathBuf::from("/tmp/empty.wav"));
        let result = DocxExporter::export_peer_discussion(&recording);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("peer discussion"));
    }

    #[test]
    fn non_soap_letter_does_not_style_p_or_a_lines_as_soap_headers() {
        let mut rec = Recording::new("letter.wav", PathBuf::from("/tmp/letter.wav"));
        rec.letter = Some(
            "Dr. Jane Doe\nA: 123 Main Street, Vancouver, BC\nP: (604) 555-0199\nS: Suite 400"
                .to_string(),
        );
        let bytes = DocxExporter::export_letter(&rec).expect("export OK");
        let paras = inspect_docx_paragraphs(&bytes);
        // paras[0] = title, paras[1] = date, paras[2..] = body lines
        assert_eq!(paras.len(), 6);
        for (text, bold, size) in &paras[2..] {
            assert!(
                !bold,
                "letter line '{text}' must not be bolded as a SOAP header"
            );
            assert_eq!(
                *size,
                Some(Sz::new(22)),
                "letter line '{text}' must use normal body size 22"
            );
        }
    }

    #[test]
    fn docx_strips_xml_illegal_c0_control_chars_and_normalizes_line_endings() {
        let dirty =
            "Line\x00One\x07\x08\r\n\tIndented\x0B\x0C\x1BTwo\rLine\x1FThree\u{FFFE}\u{FFFF}";
        let cleaned = sanitize_xml_text(dirty);
        assert_eq!(cleaned, "LineOne\n\tIndentedTwo\nLineThree");

        // End-to-end: DOCX with dirty C0 chars packs and parses back as valid OOXML.
        let mut rec = Recording::new("dirty.wav", PathBuf::from("/tmp/dirty.wav"));
        rec.letter = Some(dirty.to_string());
        let bytes = DocxExporter::export_letter(&rec).expect("DOCX export OK");
        let paras = inspect_docx_paragraphs(&bytes);
        let body_texts: Vec<&str> = paras[2..].iter().map(|(t, _, _)| t.as_str()).collect();
        assert_eq!(body_texts, vec!["LineOne", "\tIndentedTwo", "LineThree"]);
    }

    #[test]
    fn docx_export_header_uses_local_date_not_utc() {
        let mut rec = Recording::new("evening.wav", PathBuf::from("/tmp/evening.wav"));
        rec.created_at = Utc.with_ymd_and_hms(2026, 6, 15, 23, 30, 0).unwrap();
        rec.letter = Some("Dear Patient,\nThank you for visiting.".to_string());

        let expected_local = rec
            .created_at
            .with_timezone(&Local)
            .format("%Y-%m-%d")
            .to_string();
        let bytes = DocxExporter::export_letter(&rec).expect("DOCX export OK");
        let paras = inspect_docx_paragraphs(&bytes);
        assert_eq!(paras[1].0, expected_local);
    }

    #[test]
    fn docx_includes_patient_name_and_soap_billing_codes() {
        let mut rec = recording_with_soap();
        rec.patient_name = Some("Jane Doe".to_string());
        rec.metadata = serde_json::json!({
            "icd_codes": [
                { "code": "784.0", "description": "Headache", "kind": "icd9" },
                { "code": "784.0", "description": "Duplicate ignored", "kind": "icd9" },
                { "code": "307.81", "kind": "icd9" }
            ]
        });

        let bytes = DocxExporter::export_soap(&rec).expect("SOAP DOCX OK");
        let paras = inspect_docx_paragraphs(&bytes);
        assert_eq!(paras[0].0, "SOAP Note");
        assert_eq!(paras[2].0, "Patient: Jane Doe");

        let heading_idx = paras
            .iter()
            .position(|(t, _, _)| t == "Billing Codes (ICD-9)")
            .expect("billing codes heading must appear in SOAP DOCX");
        assert!(paras[heading_idx].1, "billing codes heading must be bold");
        assert_eq!(paras[heading_idx].2, Some(Sz::new(24)));
        assert_eq!(paras[heading_idx + 1].0, "- 784.0 — Headache");
        assert_eq!(paras[heading_idx + 2].0, "- 307.81");
        assert_eq!(paras.len(), heading_idx + 3);

        // Non-SOAP export includes patient header but omits SOAP billing codes.
        rec.referral = Some("Dear Colleague,\nPlease assess this patient.".to_string());
        let ref_bytes = DocxExporter::export_referral(&rec).expect("referral DOCX OK");
        let ref_paras = inspect_docx_paragraphs(&ref_bytes);
        assert_eq!(ref_paras[2].0, "Patient: Jane Doe");
        assert!(
            !ref_paras
                .iter()
                .any(|(t, _, _)| t.contains("Billing Codes"))
        );
    }

    #[test]
    fn docx_billing_codes_handles_mixed_icd_revisions() {
        let mut rec = recording_with_soap();
        rec.metadata = serde_json::json!({
            "icd_codes": [
                { "code": "401.9", "description": "Hypertension", "kind": "icd9" },
                { "code": "I10", "description": "Essential hypertension", "kind": "icd10" }
            ]
        });
        let bytes = DocxExporter::export_soap(&rec).expect("SOAP DOCX OK");
        let paras = inspect_docx_paragraphs(&bytes);
        let texts: Vec<&str> = paras.iter().map(|(t, _, _)| t.as_str()).collect();
        assert!(texts.contains(&"Billing Codes"));
        assert!(texts.contains(&"- 401.9 (ICD-9) — Hypertension"));
        assert!(texts.contains(&"- I10 (ICD-10) — Essential hypertension"));
    }
}
