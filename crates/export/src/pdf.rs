//! PDF document export using [printpdf](https://docs.rs/printpdf/0.7).
//!
//! Generates A4 PDFs with built-in Helvetica fonts (Windows-1252 only —
//! common clinical/typographic Unicode characters are transliterated to
//! ASCII/Latin-1 first, and any remaining characters outside WinAnsi are
//! mapped to `?` with a counted warning rather than silently dropped).
//! Lines longer than the printable width are wrapped at an approximate
//! character budget; long documents overflow onto additional pages
//! automatically.

use std::borrow::Cow;

use medical_core::types::recording::Recording;
use printpdf::*;

use crate::{
    DocumentKind, ExportError, ExportIcdCode, ExportResult, billing_codes_heading,
    format_billing_code_line, has_mixed_icd_kinds, icd_codes, local_export_date, patient_name,
};

// ── Exporter ─────────────────────────────────────────────────────────────────

/// Stateless PDF exporter.
///
/// All methods are associated functions — construct is unnecessary.
///
/// # Errors
///
/// Returns [`ExportError::Pdf`] when the recording is missing the required
/// content (e.g. no SOAP note or whitespace-only text for
/// [`export_soap`](Self::export_soap)) or when `printpdf` fails during font
/// loading or serialisation.
pub struct PdfExporter;

impl PdfExporter {
    /// Exports the SOAP note from a recording as a PDF document.
    ///
    /// The SOAP text is rendered with bold section headers (`S:`, `O:`, `A:`,
    /// `P:`) and the recording's local date as a subtitle.
    ///
    /// # Errors
    ///
    /// Returns [`ExportError::Pdf`] if `recording.soap_note` is `None` or
    /// empty/whitespace-only.
    pub fn export_soap(recording: &Recording) -> ExportResult<Vec<u8>> {
        let soap = recording
            .soap_note
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| ExportError::Pdf("Recording has no SOAP note".to_string()))?;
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

    /// Exports the referral letter from a recording as a PDF document.
    ///
    /// # Errors
    ///
    /// Returns [`ExportError::Pdf`] if `recording.referral` is `None` or
    /// empty/whitespace-only.
    pub fn export_referral(recording: &Recording) -> ExportResult<Vec<u8>> {
        let referral = recording
            .referral
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| ExportError::Pdf("Recording has no referral letter".to_string()))?;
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

    /// Exports the general patient letter from a recording as a PDF document.
    ///
    /// # Errors
    ///
    /// Returns [`ExportError::Pdf`] if `recording.letter` is `None` or
    /// empty/whitespace-only.
    pub fn export_letter(recording: &Recording) -> ExportResult<Vec<u8>> {
        let letter = recording
            .letter
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| ExportError::Pdf("Recording has no letter".to_string()))?;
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

    /// Exports the synopsis from a recording's metadata as a PDF document.
    ///
    /// The synopsis has no dedicated column; it is stored under
    /// `metadata.synopsis` by `generate_synopsis`.
    ///
    /// # Errors
    ///
    /// Returns [`ExportError::Pdf`] if the metadata carries no synopsis or it
    /// is empty/whitespace-only.
    pub fn export_synopsis(recording: &Recording) -> ExportResult<Vec<u8>> {
        let synopsis = crate::synopsis_text(recording)
            .ok_or_else(|| ExportError::Pdf("Recording has no synopsis".to_string()))?;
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

    /// Exports the peer-to-peer discussion note as a PDF document.
    ///
    /// # Errors
    ///
    /// Returns [`ExportError::Pdf`] if `recording.peer_discussion` is `None`
    /// or empty/whitespace-only.
    pub fn export_peer_discussion(recording: &Recording) -> ExportResult<Vec<u8>> {
        let discussion = recording
            .peer_discussion
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| ExportError::Pdf("Recording has no peer discussion note".to_string()))?;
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

// ── Renderer ─────────────────────────────────────────────────────────────────

/// SOAP section header prefixes that should be rendered in bold (only for
/// [`DocumentKind::Soap`]).
const SOAP_HEADERS: &[&str] = &["S:", "O:", "A:", "P:"];

// ── Layout constants ─────────────────────────────────────────────────────────

const A4_WIDTH: f32 = 210.0;
const A4_HEIGHT: f32 = 297.0;
const MARGIN_LEFT: f32 = 15.0;
const MARGIN_RIGHT: f32 = 15.0;
const MARGIN_TOP: f32 = 280.0;
const MARGIN_BOTTOM: f32 = 10.0;
const LINE_HEIGHT: f32 = 6.0;

const TITLE_FONT_SIZE: f32 = 16.0;
const HEADER_FONT_SIZE: f32 = 11.0;
const BODY_FONT_SIZE: f32 = 10.0;

/// PostScript points per millimetre (72 pt = 1 inch = 25.4 mm).
const PT_PER_MM: f32 = 72.0 / 25.4;

/// Conservative average glyph width for the built-in Helvetica faces, as a
/// fraction of the font size (mixed-case text averages ~0.5 em; 0.6 errs
/// toward wrapping early so a wrapped line never exceeds the printable
/// width).
const AVG_GLYPH_WIDTH_EM: f32 = 0.6;

/// Approximate characters that fit on one printed line at `font_size_pt`.
fn chars_per_line(font_size_pt: f32) -> usize {
    let printable_pt = (A4_WIDTH - MARGIN_LEFT - MARGIN_RIGHT) * PT_PER_MM;
    ((printable_pt / (font_size_pt * AVG_GLYPH_WIDTH_EM)) as usize).max(1)
}

// ── Text preparation ─────────────────────────────────────────────────────────

/// Clean ASCII/Latin-1 transliterations for common clinical and typographic
/// Unicode characters before falling back to `?`.
///
/// Checked ahead of [`win_ansi_representable`] so characters that `lopdf`'s
/// `WinAnsiEncoding` table silently drops (`\t`, `\u{00A0}`, `\u{00AD}`) or
/// that benefit from plain-ASCII clinical rendering (`≥`, `≤`, `≠`, `≈`,
/// `−`/`–`/`—`/`‑`, `μ`/`µ`, `α`/`β`/`γ`, arrows, smart quotes, `…`) render
/// cleanly and predictably without incrementing the lossy-replacement count.
fn transliterate_for_win_ansi(c: char) -> Option<&'static str> {
    match c {
        // Clinical / mathematical comparison operators
        '\u{2265}' => Some(">="), // ≥
        '\u{2264}' => Some("<="), // ≤
        '\u{2260}' => Some("!="), // ≠
        '\u{2248}' => Some("~"),  // ≈

        // Minus, dashes, and non-breaking/Unicode hyphens
        '\u{2212}' // − minus sign
        | '\u{2013}' // – en dash
        | '\u{2014}' // — em dash
        | '\u{2011}' // ‑ non-breaking hyphen
        | '\u{2010}' // ‐ hyphen
        | '\u{2012}' // ‒ figure dash
        | '\u{2015}' // ― horizontal bar
        => Some("-"),

        // Greek letters common in clinical notes and lab values
        '\u{03BC}' | '\u{00B5}' => Some("u"), // μ (Greek mu) / µ (micro sign)
        '\u{03B1}' => Some("alpha"),          // α
        '\u{03B2}' => Some("beta"),           // β
        '\u{03B3}' => Some("gamma"),          // γ
        '\u{03B4}' => Some("delta"),          // δ
        '\u{0394}' => Some("Delta"),          // Δ

        // Trend / direction arrows
        '\u{2192}' => Some("->"),     // →
        '\u{2190}' => Some("<-"),     // ←
        '\u{2194}' => Some("<->"),    // ↔
        '\u{2191}' => Some("[up]"),   // ↑
        '\u{2193}' => Some("[down]"), // ↓

        // Smart quotes & ellipsis
        '\u{2018}' | '\u{2019}' | '\u{201A}' => Some("'"),  // ‘ ’ ‚
        '\u{201C}' | '\u{201D}' | '\u{201E}' => Some("\""), // “ ” „
        '\u{2026}' => Some("..."),                          // …

        // Whitespace and invisible formatting characters (lopdf 0.31's
        // WIN_ANSI_ENCODING omits 0x09, 0x00A0, and 0x00AD)
        '\t' => Some("    "),
        '\u{00A0}' // non-breaking space
        | '\u{2002}'..='\u{200A}' // en/em/thin/hair spaces
        | '\u{202F}' // narrow no-break space
        | '\u{205F}' // medium mathematical space
        => Some(" "),
        '\u{00AD}' | '\u{200B}' | '\u{FEFF}' => Some(""),

        // Non-WinAnsi bullet variants (• U+2022 is WinAnsi 0x95 and passes through)
        '\u{2023}' | '\u{2043}' | '\u{25AA}' | '\u{25E6}' => Some("-"),

        _ => None,
    }
}

/// Is `c` inside the Windows-1252 (WinAnsi) repertoire that `printpdf` 0.7 /
/// `lopdf` 0.31 built-in fonts encode? Anything else has no glyph and is
/// dropped silently by the encoder unless mapped first.
fn win_ansi_representable(c: char) -> bool {
    match c {
        ' '..='~' => true, // printable ASCII
        // Latin-1 supplement (excluding U+00A0 NBSP and U+00AD soft hyphen,
        // which lopdf omits from WIN_ANSI_ENCODING and which are transliterated
        // above). Preserves ±, °, ×, ÷, é, ñ, ü, etc.
        '\u{A1}'..='\u{AC}' | '\u{AE}'..='\u{FF}' => true,
        // The Windows-1252 0x80–0x9F special block (defined code points
        // only): € ‚ ƒ „ … † ‡ ˆ ‰ Š ‹ Œ Ž ' ' " " • – — ˜ ™ š › œ ž Ÿ
        '\u{20AC}' | '\u{201A}' | '\u{0192}' | '\u{201E}' | '\u{2026}' | '\u{2020}'
        | '\u{2021}' | '\u{02C6}' | '\u{2030}' | '\u{0160}' | '\u{2039}' | '\u{0152}'
        | '\u{017D}' | '\u{2018}' | '\u{2019}' | '\u{201C}' | '\u{201D}' | '\u{2022}'
        | '\u{2013}' | '\u{2014}' | '\u{02DC}' | '\u{2122}' | '\u{0161}' | '\u{203A}'
        | '\u{0153}' | '\u{017E}' | '\u{0178}' => true,
        _ => false,
    }
}

/// Map a single line of text onto the Windows-1252 repertoire: common clinical
/// and typographic Unicode characters are transliterated cleanly first;
/// Latin-1/WinAnsi characters pass through intact; any remaining characters
/// outside WinAnsi become `?` (counted) so the export proceeds without
/// silently losing bytes.
fn to_win_ansi(input: &str) -> (String, usize) {
    let mut out = String::with_capacity(input.len());
    let mut replaced = 0usize;
    for c in input.chars() {
        if let Some(transliterated) = transliterate_for_win_ansi(c) {
            out.push_str(transliterated);
        } else if win_ansi_representable(c) {
            out.push(c);
        } else {
            replaced += 1;
            out.push('?');
        }
    }
    (out, replaced)
}

/// Prepare a single-line header field (`title` or `date`) for WinAnsi PDF
/// rendering: collapse any embedded line breaks into spaces and map through
/// [`to_win_ansi`].
fn sanitize_single_line(input: &str) -> (String, usize) {
    if input.contains('\n') || input.contains('\r') {
        let collapsed: String = input
            .chars()
            .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
            .collect();
        to_win_ansi(&collapsed)
    } else {
        to_win_ansi(input)
    }
}

/// Normalize `\r\n` and bare `\r` to `\n` without allocating when the input
/// already uses `\n`-only line endings.
fn normalize_line_endings(input: &str) -> Cow<'_, str> {
    if input.contains('\r') {
        Cow::Owned(input.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(input)
    }
}

/// One rendered body line: the (possibly wrapped) text plus whether it is
/// a bold SOAP section header.
struct BodyLine {
    text: String,
    header: bool,
}

/// Split `body` into rendered lines, mapping each source line through
/// [`to_win_ansi`] *after* splitting on line breaks (so `\n`/`\r` are never
/// replaced with `?`), and wrapping each line at the approximate character
/// budget for its font size. Empty source lines are preserved as empty
/// rendered lines.
///
/// Returns `(lines, unrepresentable_char_count)`.
fn layout_body_lines(body: &str, kind: DocumentKind) -> (Vec<BodyLine>, usize) {
    let normalized = normalize_line_endings(body);
    let apply_soap_headers = kind.apply_soap_headers();
    let mut out = Vec::new();
    let mut replaced_total = 0usize;

    for raw_line in normalized.lines() {
        let (mapped_line, replaced) = to_win_ansi(raw_line);
        replaced_total += replaced;

        let header = apply_soap_headers && SOAP_HEADERS.iter().any(|&h| mapped_line.starts_with(h));
        let budget = chars_per_line(if header {
            HEADER_FONT_SIZE
        } else {
            BODY_FONT_SIZE
        });
        for text in wrap_line(&mapped_line, budget) {
            out.push(BodyLine { text, header });
        }
    }

    (out, replaced_total)
}

/// Greedy word-wrap at an approximate character budget, preserving practical
/// leading indentation (capped at half the line budget so text always has room
/// to wrap). A single word longer than the remaining budget is hard-split
/// (nothing is dropped); an empty or whitespace-only line yields one empty
/// output line.
fn wrap_line(line: &str, budget: usize) -> Vec<String> {
    let budget = budget.max(1);
    if line.trim().is_empty() {
        return vec![String::new()];
    }

    let raw_indent = line.chars().take_while(|&c| c == ' ').count();
    let indent_len = raw_indent.min(budget / 2);
    let indent = " ".repeat(indent_len);
    let content_budget = (budget - indent_len).max(1);

    let mut out: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in line.split_whitespace() {
        // A word on its own longer than the content budget: hard-split it.
        let mut word_chars = word.chars().collect::<Vec<_>>();
        while word_chars.len() > content_budget {
            if !current.is_empty() {
                out.push(format!("{indent}{}", std::mem::take(&mut current)));
            }
            let head: String = word_chars.drain(..content_budget).collect();
            out.push(format!("{indent}{head}"));
        }
        let word: String = word_chars.into_iter().collect();
        if word.is_empty() {
            continue;
        }
        let separator = if current.is_empty() { 0 } else { 1 };
        if current.chars().count() + separator + word.chars().count() > content_budget
            && !current.is_empty()
        {
            out.push(format!("{indent}{}", std::mem::take(&mut current)));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(&word);
    }
    if !current.is_empty() {
        out.push(format!("{indent}{current}"));
    }
    out
}

// ── Document assembly ────────────────────────────────────────────────────────

/// Renders a generic A4 PDF with a title, date subtitle, and line-by-line body.
///
/// Equivalent to [`render_document_with_kind`] with [`DocumentKind::Generic`]
/// (no SOAP `S:`/`O:`/`A:`/`P:` section header styling).
///
/// # Errors
///
/// Returns [`ExportError::Pdf`] if `body` is empty/whitespace-only, the
/// built-in fonts cannot be loaded, or the document cannot be serialised.
pub fn render_document(title: &str, body: &str, date: &str) -> ExportResult<Vec<u8>> {
    render_document_with_kind(title, body, date, DocumentKind::Generic)
}

/// Renders an A4 PDF with a title, date subtitle, and line-by-line body styled
/// according to `kind`.
///
/// # Layout
///
/// - **Title**: 16 pt Helvetica-Bold, left-aligned.
/// - **Date**: 10 pt Helvetica, left-aligned below the title.
/// - **Body**: one paragraph per source line. When `kind` is
///   [`DocumentKind::Soap`], lines starting with `S:`, `O:`, `A:`, or `P:` are
///   rendered in 11 pt Helvetica-Bold; all other lines (and all lines in
///   letters, referrals, synopses, and peer discussions) are rendered in 10 pt
///   Helvetica. Lines longer than the printable width are wrapped at an
///   approximate character budget while preserving leading indentation.
/// - Common clinical and typographic Unicode characters are transliterated to
///   ASCII/Latin-1; any remaining characters outside the Windows-1252
///   repertoire of the built-in fonts are mapped to `?`. When any lossy `?`
///   replacements occur, a single counted warning is emitted (no content) and
///   the export proceeds.
/// - When the y-cursor falls below the 10 mm bottom margin a new A4 page is
///   appended and rendering continues from the top.
///
/// # Errors
///
/// Returns [`ExportError::Pdf`] if `body` is empty/whitespace-only, the
/// built-in fonts cannot be loaded, or the document cannot be serialised.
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
    if body.trim().is_empty() {
        return Err(ExportError::Pdf("Document body is empty".to_string()));
    }

    let (mapped_title, title_replaced) = sanitize_single_line(title);
    let (mapped_date, date_replaced) = sanitize_single_line(date);
    let (patient_lines, patient_replaced) = match patient.map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => {
            let (mapped, rep) = sanitize_single_line(&format!("Patient: {name}"));
            let wrapped = wrap_line(&mapped, chars_per_line(BODY_FONT_SIZE));
            (wrapped, rep)
        }
        None => (Vec::new(), 0),
    };
    let (mut body_lines, body_replaced) = layout_body_lines(body, kind);

    if body_lines.iter().all(|l| l.text.trim().is_empty()) {
        return Err(ExportError::Pdf("Document body is empty".to_string()));
    }

    let mut codes_replaced = 0usize;
    if !billing_codes.is_empty() {
        body_lines.push(BodyLine {
            text: String::new(),
            header: false,
        });
        let heading = billing_codes_heading(billing_codes);
        let (mapped_heading, rep) = sanitize_single_line(heading);
        codes_replaced += rep;
        for text in wrap_line(&mapped_heading, chars_per_line(HEADER_FONT_SIZE)) {
            body_lines.push(BodyLine { text, header: true });
        }
        let mixed = has_mixed_icd_kinds(billing_codes);
        let code_budget = chars_per_line(BODY_FONT_SIZE);
        for code in billing_codes {
            let raw = format_billing_code_line(code, mixed);
            let (mapped, rep) = sanitize_single_line(&raw);
            codes_replaced += rep;
            for text in wrap_line(&mapped, code_budget) {
                body_lines.push(BodyLine {
                    text,
                    header: false,
                });
            }
        }
    }

    let replaced =
        title_replaced + date_replaced + patient_replaced + body_replaced + codes_replaced;
    if replaced > 0 {
        // Count only — never the text (PHI).
        tracing::warn!(
            count = replaced,
            "PDF export: replaced characters outside the built-in fonts' Windows-1252 repertoire with '?'"
        );
    }

    let (doc, page1, layer1) =
        PdfDocument::new(&mapped_title, Mm(A4_WIDTH), Mm(A4_HEIGHT), "Main Layer");

    let font = doc
        .add_builtin_font(BuiltinFont::Helvetica)
        .map_err(|e| ExportError::Pdf(format!("Font load error: {e}")))?;
    let font_bold = doc
        .add_builtin_font(BuiltinFont::HelveticaBold)
        .map_err(|e| ExportError::Pdf(format!("Bold font load error: {e}")))?;

    let mut current_layer = doc.get_page(page1).get_layer(layer1);
    let mut y = MARGIN_TOP;

    // Title
    current_layer.use_text(
        mapped_title.as_str(),
        TITLE_FONT_SIZE,
        Mm(MARGIN_LEFT),
        Mm(y),
        &font_bold,
    );
    y -= LINE_HEIGHT * 1.5;

    // Date
    current_layer.use_text(
        mapped_date.as_str(),
        BODY_FONT_SIZE,
        Mm(MARGIN_LEFT),
        Mm(y),
        &font,
    );

    if patient_lines.is_empty() {
        y -= LINE_HEIGHT * 2.0;
    } else {
        y -= LINE_HEIGHT;
        for line in &patient_lines {
            if y < MARGIN_BOTTOM {
                let (new_page, new_layer) = doc.add_page(Mm(A4_WIDTH), Mm(A4_HEIGHT), "Main Layer");
                current_layer = doc.get_page(new_page).get_layer(new_layer);
                y = MARGIN_TOP;
            }
            current_layer.use_text(line.as_str(), BODY_FONT_SIZE, Mm(MARGIN_LEFT), Mm(y), &font);
            y -= LINE_HEIGHT;
        }
        y -= LINE_HEIGHT;
    }

    // Body — line by line (wrapped), one page overflow check per rendered
    // line so wrapped tails also paginate.
    for BodyLine { text, header } in body_lines {
        if y < MARGIN_BOTTOM {
            // Page overflow — create a new page and continue.
            let (new_page, new_layer) = doc.add_page(Mm(A4_WIDTH), Mm(A4_HEIGHT), "Main Layer");
            current_layer = doc.get_page(new_page).get_layer(new_layer);
            y = MARGIN_TOP;
        }
        if header {
            current_layer.use_text(
                text.as_str(),
                HEADER_FONT_SIZE,
                Mm(MARGIN_LEFT),
                Mm(y),
                &font_bold,
            );
        } else {
            current_layer.use_text(text.as_str(), BODY_FONT_SIZE, Mm(MARGIN_LEFT), Mm(y), &font);
        }
        y -= LINE_HEIGHT;
    }

    let mut buf: Vec<u8> = Vec::new();
    doc.save(&mut std::io::BufWriter::new(&mut buf))
        .map_err(|e| ExportError::Pdf(format!("PDF save error: {e}")))?;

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

    /// Extract uncompressed PDF content streams (printpdf 0.7 skips FlateDecode
    /// compression in debug test builds). Returns `None` if streams are
    /// compressed (e.g. under `--release`).
    fn extract_pdf_tj_lines(pdf_bytes: &[u8]) -> Option<Vec<(String, String)>> {
        let mut combined = String::new();
        let mut pos = 0usize;
        let mut saw_compressed = false;
        while let Some(rel) = pdf_bytes[pos..].windows(6).position(|w| w == b"stream") {
            let stream_kw = pos + rel;
            // Skip `endstream` false positives.
            if stream_kw >= 3 && &pdf_bytes[stream_kw - 3..stream_kw] == b"end" {
                pos = stream_kw + 6;
                continue;
            }
            let mut data_start = stream_kw + 6;
            if pdf_bytes.get(data_start) == Some(&b'\r') {
                data_start += 1;
            }
            if pdf_bytes.get(data_start) == Some(&b'\n') {
                data_start += 1;
            }
            let Some(end_rel) = pdf_bytes[data_start..]
                .windows(9)
                .position(|w| w == b"endstream")
            else {
                break;
            };
            let dict_window_start = stream_kw.saturating_sub(256);
            if pdf_bytes[dict_window_start..stream_kw]
                .windows(11)
                .any(|w| w == b"FlateDecode")
            {
                saw_compressed = true;
            } else {
                let raw = &pdf_bytes[data_start..data_start + end_rel];
                combined.push_str(&String::from_utf8_lossy(raw));
                combined.push('\n');
            }
            pos = data_start + end_rel + 9;
        }

        let mut current_font = String::new();
        let mut out = Vec::new();
        for line in combined.lines() {
            let trimmed = line.trim();
            if trimmed.ends_with(" Tf") {
                current_font = trimmed.to_string();
            } else if let Some(rest) = trimmed.strip_prefix('<')
                && let Some(hex) = rest.strip_suffix("> Tj")
            {
                let bytes: Vec<u8> = (0..hex.len())
                    .step_by(2)
                    .filter_map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
                    .collect();
                // WinAnsi bytes 0x20..=0x7E and 0xA1..=0xFF map 1:1 to Latin-1 chars.
                let decoded: String = bytes.into_iter().map(char::from).collect();
                out.push((current_font.clone(), decoded));
            }
        }
        if out.is_empty() && saw_compressed {
            None
        } else {
            Some(out)
        }
    }

    #[test]
    fn export_soap_produces_pdf() {
        let recording = recording_with_soap();
        let bytes = PdfExporter::export_soap(&recording).expect("export OK");
        assert!(!bytes.is_empty());
        // PDF files start with the %PDF- magic bytes
        assert!(bytes.starts_with(b"%PDF-"), "not a valid PDF");
    }

    #[test]
    fn export_without_note_errors() {
        let recording = Recording::new("empty.wav", PathBuf::from("/tmp/empty.wav"));
        let result = PdfExporter::export_soap(&recording);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("SOAP note"));
    }

    #[test]
    fn export_referral_without_referral_errors() {
        let recording = Recording::new("empty.wav", PathBuf::from("/tmp/empty.wav"));
        let result = PdfExporter::export_referral(&recording);
        assert!(result.is_err());
    }

    #[test]
    fn export_letter_without_letter_errors() {
        let recording = Recording::new("empty.wav", PathBuf::from("/tmp/empty.wav"));
        let result = PdfExporter::export_letter(&recording);
        assert!(result.is_err());
    }

    #[test]
    fn export_rejects_empty_and_whitespace_only_bodies() {
        for blank in ["", "   ", "\n\t\r\n", "\u{00A0}  "] {
            let mut rec = Recording::new("blank.wav", PathBuf::from("/tmp/blank.wav"));
            rec.soap_note = Some(blank.to_string());
            rec.referral = Some(blank.to_string());
            rec.letter = Some(blank.to_string());
            rec.peer_discussion = Some(blank.to_string());
            rec.metadata = serde_json::json!({ "synopsis": blank });

            assert!(PdfExporter::export_soap(&rec).is_err());
            assert!(PdfExporter::export_referral(&rec).is_err());
            assert!(PdfExporter::export_letter(&rec).is_err());
            assert!(PdfExporter::export_peer_discussion(&rec).is_err());
            assert!(PdfExporter::export_synopsis(&rec).is_err());
            assert!(render_document("Letter", blank, "2026-05-01").is_err());
        }
    }

    #[test]
    fn export_long_soap_creates_multi_page_pdf() {
        let mut rec = Recording::new("test.wav", PathBuf::from("/tmp/test.wav"));
        rec.soap_note = Some(
            (0..200)
                .map(|i| format!("Line {i}: Patient presents with symptoms"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        rec.patient_name = Some("Test Patient".into());
        let bytes = PdfExporter::export_soap(&rec).unwrap();
        assert!(bytes.len() > 100);
        assert_eq!(&bytes[0..5], b"%PDF-");
    }

    #[test]
    fn export_synopsis_produces_pdf() {
        let mut rec = Recording::new("visit.wav", PathBuf::from("/tmp/visit.wav"));
        rec.metadata = serde_json::json!({ "synopsis": "Brief synopsis: tension headache." });
        let bytes = PdfExporter::export_synopsis(&rec).expect("export OK");
        assert!(bytes.starts_with(b"%PDF-"), "not a valid PDF");
    }

    #[test]
    fn export_synopsis_without_synopsis_errors() {
        let recording = Recording::new("empty.wav", PathBuf::from("/tmp/empty.wav"));
        let result = PdfExporter::export_synopsis(&recording);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("synopsis"));
    }

    #[test]
    fn export_synopsis_ignores_empty_string() {
        let mut rec = Recording::new("empty.wav", PathBuf::from("/tmp/empty.wav"));
        rec.metadata = serde_json::json!({ "synopsis": "" });
        let result = PdfExporter::export_synopsis(&rec);
        assert!(result.is_err());
    }

    #[test]
    fn export_peer_discussion_produces_pdf() {
        let mut rec = Recording::new("visit.wav", PathBuf::from("/tmp/visit.wav"));
        rec.peer_discussion = Some("Discussion: recommend MRI to rule out pathology.".to_string());
        let bytes = PdfExporter::export_peer_discussion(&rec).expect("export OK");
        assert!(bytes.starts_with(b"%PDF-"), "not a valid PDF");
    }

    #[test]
    fn export_peer_discussion_without_note_errors() {
        let recording = Recording::new("empty.wav", PathBuf::from("/tmp/empty.wav"));
        let result = PdfExporter::export_peer_discussion(&recording);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("peer discussion"));
    }

    // ── P0 #1: Multi-line PDF layout preserves newlines without `?` ─────────

    #[test]
    fn multiline_letter_preserves_breaks_and_produces_no_question_marks() {
        let body =
            "Dear Dr. Smith,\n\nThank you for seeing this patient.\r\nSincerely,\nDr. Jane Doe";
        let (lines, replaced) = layout_body_lines(body, DocumentKind::Letter);
        assert_eq!(
            replaced, 0,
            "normal multi-line letter must have zero replacements"
        );
        let texts: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "Dear Dr. Smith,",
                "",
                "Thank you for seeing this patient.",
                "Sincerely,",
                "Dr. Jane Doe",
            ]
        );

        let pdf_bytes =
            render_document_with_kind("Letter", body, "2026-05-01", DocumentKind::Letter)
                .expect("PDF render OK");
        assert!(pdf_bytes.starts_with(b"%PDF-"));
        if let Some(tj_lines) = extract_pdf_tj_lines(&pdf_bytes) {
            let rendered_texts: Vec<&str> = tj_lines.iter().map(|(_, t)| t.as_str()).collect();
            assert_eq!(
                rendered_texts,
                vec![
                    "Letter",
                    "2026-05-01",
                    "Dear Dr. Smith,",
                    "",
                    "Thank you for seeing this patient.",
                    "Sincerely,",
                    "Dr. Jane Doe",
                ]
            );
            assert!(
                rendered_texts.iter().all(|t| !t.contains('?')),
                "multi-line ASCII letter must not contain '?' from newline corruption: {rendered_texts:?}"
            );
        }
    }

    // ── P1 #15: Clinical Unicode transliteration ────────────────────────────

    #[test]
    fn clinical_unicode_transliterates_cleanly_without_question_marks() {
        let (mapped, count) = to_win_ansi("HbA1c ≥ 7.0%, eGFR ≤ 60, K ≠ 5.0, BMI ≈ 24");
        assert_eq!(count, 0);
        assert_eq!(mapped, "HbA1c >= 7.0%, eGFR <= 60, K != 5.0, BMI ~ 24");

        let (mapped, count) = to_win_ansi("T-score −2.8, dose 50 μg / 25 µg");
        assert_eq!(count, 0);
        assert_eq!(mapped, "T-score -2.8, dose 50 ug / 25 ug");

        let (mapped, count) = to_win_ansi("α-blocker, β-blocker, γ-GT, ΔCr");
        assert_eq!(count, 0);
        assert_eq!(mapped, "alpha-blocker, beta-blocker, gamma-GT, DeltaCr");

        let (mapped, count) = to_win_ansi("BP ↑ → start ACEi ← follow-up, HR ↓");
        assert_eq!(count, 0);
        assert_eq!(mapped, "BP [up] -> start ACEi <- follow-up, HR [down]");

        let (mapped, count) =
            to_win_ansi("‘patient’ says “better”… non\u{2011}breaking\u{00A0}space");
        assert_eq!(count, 0);
        assert_eq!(mapped, "'patient' says \"better\"... non-breaking space");

        // Latin-1 / WinAnsi characters supported by Helvetica stay intact.
        let (mapped, count) = to_win_ansi("37.5°C ± 0.2, 2×3÷1, café • bullets");
        assert_eq!(count, 0);
        assert_eq!(mapped, "37.5°C ± 0.2, 2×3÷1, café • bullets");

        // End-to-end PDF stream check for clinical Unicode (including title & date).
        let body = "HbA1c ≥ 7.0%\nT-score −2.8\nLevothyroxine 50 μg daily";
        let pdf_bytes = render_document_with_kind(
            "Letter — Follow-up",
            body,
            "2026–05–01",
            DocumentKind::Letter,
        )
        .expect("PDF render OK");
        assert!(pdf_bytes.starts_with(b"%PDF-"));
        if let Some(tj_lines) = extract_pdf_tj_lines(&pdf_bytes) {
            let rendered_texts: Vec<&str> = tj_lines.iter().map(|(_, t)| t.as_str()).collect();
            assert_eq!(
                rendered_texts,
                vec![
                    "Letter - Follow-up",
                    "2026-05-01",
                    "HbA1c >= 7.0%",
                    "T-score -2.8",
                    "Levothyroxine 50 ug daily",
                ]
            );
            assert!(
                rendered_texts.iter().all(|t| !t.contains('?')),
                "clinical Unicode must not become '?': {rendered_texts:?}"
            );
        }
    }

    // ── P2 #17: SOAP header styling scoped to SOAP documents only ───────────

    #[test]
    fn non_soap_letters_do_not_style_p_or_a_lines_as_soap_headers() {
        let letter_body = "Dr. Jane Doe\nA: 123 Main Street, Vancouver, BC\nP: (604) 555-0199\nS: Suite 400\nO: Mon-Fri";
        let (letter_lines, _) = layout_body_lines(letter_body, DocumentKind::Letter);
        assert!(
            letter_lines.iter().all(|l| !l.header),
            "letter lines starting with A:/P:/S:/O: must never be styled as SOAP headers"
        );

        let (referral_lines, _) = layout_body_lines(letter_body, DocumentKind::Referral);
        assert!(
            referral_lines.iter().all(|l| !l.header),
            "referral lines starting with A:/P:/S:/O: must never be styled as SOAP headers"
        );

        // Verify in the rendered PDF stream: all body lines use regular 10pt, never 11pt bold.
        let pdf_bytes =
            render_document_with_kind("Letter", letter_body, "2026-05-01", DocumentKind::Letter)
                .expect("PDF render OK");
        if let Some(tj_lines) = extract_pdf_tj_lines(&pdf_bytes) {
            for (font, text) in &tj_lines[2..] {
                assert_eq!(
                    font, "/Helvetica 10 Tf",
                    "letter line '{text}' must use regular 10pt font, not SOAP header styling"
                );
            }
        }

        // Contrast with SOAP: S:/O:/A:/P: MUST receive 11pt bold header styling.
        let soap_pdf = render_document_with_kind(
            "SOAP Note",
            "S: Headache\nO: Normal\nA: Tension\nP: Rest",
            "2026-05-01",
            DocumentKind::Soap,
        )
        .expect("SOAP PDF OK");
        if let Some(soap_tj) = extract_pdf_tj_lines(&soap_pdf) {
            for (font, text) in &soap_tj[2..] {
                assert_eq!(
                    font, "/Helvetica-Bold 11 Tf",
                    "SOAP header line '{text}' must use 11pt Helvetica-Bold"
                );
            }
        }
    }

    #[test]
    fn export_header_uses_local_date_not_utc() {
        let mut rec = Recording::new("evening.wav", PathBuf::from("/tmp/evening.wav"));
        rec.created_at = Utc.with_ymd_and_hms(2026, 6, 15, 23, 30, 0).unwrap();
        rec.letter = Some("Dear Patient,\nThank you for visiting.".to_string());

        let expected_local = rec
            .created_at
            .with_timezone(&Local)
            .format("%Y-%m-%d")
            .to_string();
        let pdf_bytes = PdfExporter::export_letter(&rec).expect("export OK");
        if let Some(tj_lines) = extract_pdf_tj_lines(&pdf_bytes) {
            assert_eq!(
                tj_lines[1].1, expected_local,
                "PDF header date should match local date {expected_local}"
            );
        }
    }

    // ── Wrap + WinAnsi mapping (2026-10-08 review) ─────────────────────────

    #[test]
    fn layout_wraps_lines_longer_than_the_page_width() {
        // One source line far past the printable width (~85 chars at 10 pt).
        let long = "word ".repeat(200).trim_end().to_string();
        let (lines, replaced) = layout_body_lines(&long, DocumentKind::Soap);
        assert_eq!(replaced, 0);
        assert!(
            lines.len() > 1,
            "a line longer than the page width must be wrapped, got {} line",
            lines.len()
        );
        for line in &lines {
            assert!(
                line.text.chars().count() <= chars_per_line(BODY_FONT_SIZE),
                "wrapped line exceeds the budget: {}",
                line.text.chars().count()
            );
        }
        // Nothing lost: every source word appears in the wrapped output.
        let joined = lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        for word in long.split_whitespace() {
            assert!(joined.contains(word), "word lost to wrapping: {word}");
        }
    }

    #[test]
    fn layout_wraps_overlong_header_lines_at_the_header_budget() {
        let header = format!("S: {}", "detail ".repeat(100));
        let (lines, _) = layout_body_lines(header.trim_end(), DocumentKind::Soap);
        assert!(lines.len() > 1, "header line must wrap");
        assert!(lines[0].header, "wrapped tail keeps the header flag");
        for line in &lines {
            assert!(line.text.chars().count() <= chars_per_line(HEADER_FONT_SIZE));
        }
    }

    #[test]
    fn layout_preserves_short_lines_and_empty_lines() {
        let (lines, _) = layout_body_lines(
            "S: Patient reports headache\n\nO: BP 120/80",
            DocumentKind::Soap,
        );
        assert_eq!(lines.len(), 3);
        assert!(lines[0].header);
        assert_eq!(lines[1].text, "", "empty line keeps its vertical slot");
        assert!(lines[2].header);
        assert_eq!(lines[0].text, "S: Patient reports headache");
    }

    #[test]
    fn wrap_line_preserves_leading_indentation_and_respects_budget() {
        assert_eq!(
            wrap_line("    - Take with food", 40),
            vec!["    - Take with food"]
        );
        let wrapped = wrap_line("  hello world again", 12);
        assert_eq!(wrapped, vec!["  hello", "  world", "  again"]);
        for line in &wrapped {
            assert!(line.chars().count() <= 12);
        }

        // Excessive indentation is capped so content still wraps within budget.
        let extreme = format!("{}abc def", " ".repeat(50));
        let wrapped_extreme = wrap_line(&extreme, 12);
        assert!(wrapped_extreme.iter().all(|l| l.chars().count() <= 12));
        assert!(wrapped_extreme.iter().any(|l| l.contains("abc")));
        assert!(wrapped_extreme.iter().any(|l| l.contains("def")));
    }

    #[test]
    fn wrap_line_hard_splits_an_overlong_single_word() {
        let wrapped = wrap_line("abcdefghij", 4);
        assert_eq!(wrapped, vec!["abcd", "efgh", "ij"]);
    }

    #[test]
    fn win_ansi_mapping_replaces_out_of_repertoire_chars() {
        // CJK has no WinAnsi byte — replaced, counted.
        let (mapped, count) = to_win_ansi("血压 blood pressure");
        assert_eq!(count, 2);
        assert!(mapped.starts_with("??"));
        assert!(mapped.contains("blood pressure"));

        // Em dash transliterates to ASCII hyphen; Latin-1 é and bullet • stay intact.
        let (mapped, count) = to_win_ansi("pain — café • bullets");
        assert_eq!(count, 0);
        assert_eq!(mapped, "pain - café • bullets");
    }

    #[test]
    fn export_with_cjk_characters_replaces_and_does_not_panic() {
        let mut rec = recording_with_soap();
        rec.soap_note = Some("S: 血压偏高\nA: 头痛\nP: 继续观察".to_string());
        let bytes = PdfExporter::export_soap(&rec).expect("export with replacements succeeds");
        assert!(bytes.starts_with(b"%PDF-"), "still a valid PDF");
    }

    #[test]
    fn export_includes_patient_name_and_soap_billing_codes_in_pdf() {
        let mut rec = recording_with_soap();
        rec.patient_name = Some("Jane Doe".to_string());
        rec.metadata = serde_json::json!({
            "icd_codes": [
                { "code": "784.0", "description": "Headache", "kind": "icd9" },
                { "code": "307.81", "description": null, "kind": "icd9" }
            ]
        });

        let pdf_bytes = PdfExporter::export_soap(&rec).expect("SOAP PDF OK");
        assert!(pdf_bytes.starts_with(b"%PDF-"));
        if let Some(tj_lines) = extract_pdf_tj_lines(&pdf_bytes) {
            let texts: Vec<&str> = tj_lines.iter().map(|(_, t)| t.as_str()).collect();
            assert!(
                texts.contains(&"Patient: Jane Doe"),
                "patient name missing from PDF header: {texts:?}"
            );
            assert!(
                texts.contains(&"Billing Codes (ICD-9)"),
                "billing codes heading missing from SOAP PDF: {texts:?}"
            );
            assert!(
                texts.contains(&"- 784.0 - Headache"),
                "billing code with description missing: {texts:?}"
            );
            assert!(
                texts.contains(&"- 307.81"),
                "billing code without description missing: {texts:?}"
            );
            let heading_font = tj_lines
                .iter()
                .find(|(_, t)| t == "Billing Codes (ICD-9)")
                .map(|(f, _)| f.as_str());
            assert_eq!(heading_font, Some("/Helvetica-Bold 11 Tf"));
        }

        // Non-SOAP documents include patient_name header but NOT SOAP billing codes.
        rec.letter = Some("Dear Jane,\nPlease follow up in two weeks.".to_string());
        let letter_pdf = PdfExporter::export_letter(&rec).expect("letter PDF OK");
        if let Some(tj_lines) = extract_pdf_tj_lines(&letter_pdf) {
            let texts: Vec<&str> = tj_lines.iter().map(|(_, t)| t.as_str()).collect();
            assert!(texts.contains(&"Patient: Jane Doe"));
            assert!(!texts.iter().any(|t| t.contains("Billing Codes")));
        }
    }
}
