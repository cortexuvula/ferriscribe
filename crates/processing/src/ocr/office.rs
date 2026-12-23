//! Office document text extractors (`.docx`, `.xlsx`) for the OCR pipeline.
//!
//! Both extractors open user files via
//! `medical_security::secure_fs::open_readonly_nofollow` (preventing symlink
//! TOCTOU swaps), bound decompressed ZIP sizes to block zip bombs, and emit
//! PHI-safe logs containing only static error categories and byte counts.

use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use super::{OcrError, OcrPageResult, ocr_error_category};

/// Maximum decompressed bytes read from `word/document.xml` in a `.docx` file.
const MAX_DOCX_XML_BYTES: u64 = 10 * 1024 * 1024;

/// Maximum total uncompressed bytes across all ZIP entries in an `.xlsx`
/// workbook before rejecting it as a potential zip bomb (50 MiB).
pub(super) const MAX_XLSX_UNCOMPRESSED_BYTES: u64 = 50 * 1024 * 1024;

/// Maximum number of ZIP entries allowed inside an `.xlsx` archive.
const MAX_XLSX_ZIP_ENTRIES: usize = 10_000;

/// Maximum extracted text size from an `.xlsx` workbook before truncating with
/// a user-visible notice (2 MiB).
pub(super) const MAX_XLSX_EXTRACTED_BYTES: usize = 2 * 1024 * 1024;

/// Truncation notice appended when `.xlsx` extracted text hits
/// [`MAX_XLSX_EXTRACTED_BYTES`].
pub(super) const XLSX_TRUNCATION_NOTICE: &str =
    "[Truncated: spreadsheet text exceeded the extraction limit.]";

/// Extract text from a `.docx` file by reading `word/document.xml` from the ZIP
/// archive and concatenating all `<w:t>` element contents, preserving paragraph
/// breaks (`<w:p>`), line breaks (`<w:br/>`, `<w:cr/>`), and tabs (`<w:tab/>`).
pub(super) fn extract_docx_text(path: &Path) -> Result<String, OcrError> {
    let file = medical_security::secure_fs::open_readonly_nofollow(path)
        .map_err(|e| OcrError::ReadError(e.to_string()))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| OcrError::DocxExtraction(format!("docx open: {e}")))?;

    let mut document_xml = String::new();
    for i in 0..archive.len() {
        let zf = archive
            .by_index(i)
            .map_err(|e| OcrError::DocxExtraction(format!("docx read: {e}")))?;
        let entry_name = zf
            .name()
            .map_err(|e| OcrError::DocxExtraction(format!("docx entry name: {e}")))?;
        if entry_name == "word/document.xml" {
            zf.take(MAX_DOCX_XML_BYTES)
                .read_to_string(&mut document_xml)
                .map_err(|e| OcrError::DocxExtraction(format!("docx xml read: {e}")))?;
            break;
        }
    }

    if document_xml.is_empty() {
        return Err(OcrError::DocxExtraction(
            "docx: word/document.xml not found".into(),
        ));
    }

    use quick_xml::Reader;
    use quick_xml::events::Event;
    let mut reader = Reader::from_str(&document_xml);
    // No trimming: since quick-xml 0.41, an entity reference splits the
    // surrounding text into separate events, so trimming event edges would
    // eat spaces adjacent to entities ("pain & pressure" → "pain&pressure").
    // Whitespace between tags is skipped anyway by the `in_t` guard below.
    reader.config_mut().trim_text(false);
    let mut text_parts = Vec::new();
    let mut buf = Vec::new();
    let mut in_paragraph = false;
    let mut in_t = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.name();
                match name.as_ref() {
                    "w:t" => in_t = true,
                    "w:p" => in_paragraph = true,
                    "w:br" | "w:cr" if in_paragraph => text_parts.push("\n".to_string()),
                    "w:tab" if in_paragraph => text_parts.push("\t".to_string()),
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let name = e.name();
                match name.as_ref() {
                    "w:br" | "w:cr" if in_paragraph => text_parts.push("\n".to_string()),
                    "w:tab" if in_paragraph => text_parts.push("\t".to_string()),
                    _ => {}
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                if name.as_ref() == "w:t" {
                    in_t = false;
                } else if name.as_ref() == "w:p" && in_paragraph {
                    text_parts.push("\n".to_string());
                    in_paragraph = false;
                }
            }
            Ok(Event::Text(e)) if in_t => {
                text_parts.push(e.into_inner().into_owned());
            }
            Ok(Event::GeneralRef(e)) if in_t => {
                if let Some(text) = resolve_xml_entity(&e) {
                    text_parts.push(text);
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => {
                // PHI hygiene: never log quick_xml error strings which may embed
                // offending XML text fragments from patient documents.
                tracing::warn!(
                    kind = "docx",
                    error_kind = "xml_parse",
                    "OCR: docx XML parse error, partial extraction"
                );
                break;
            }
            _ => {}
        }
        buf.clear();
    }

    Ok(text_parts.join("").trim().to_string())
}

/// Resolve a quick-xml `GeneralRef` (the content between `&` and `;`) to its
/// replacement text: the five predefined XML entities plus decimal (`#38`)
/// and hex (`#x26`) character references. Unknown entities resolve to `None`
/// and are skipped — partial extraction continues, matching the parse-error
/// path's stance.
pub(super) fn resolve_xml_entity(content: &str) -> Option<String> {
    Some(match content {
        "amp" => "&".into(),
        "lt" => "<".into(),
        "gt" => ">".into(),
        "quot" => "\"".into(),
        "apos" => "'".into(),
        _ if content.starts_with('#') => {
            let code = if let Some(hex) = content
                .strip_prefix("#x")
                .or_else(|| content.strip_prefix("#X"))
            {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                content[1..].parse::<u32>().ok()?
            };
            char::from_u32(code)?.to_string()
        }
        _ => return None,
    })
}

/// Pre-check an `.xlsx` ZIP archive's entry count and total uncompressed size
/// to reject zip bombs before handing the verified handle to `calamine`.
fn validate_xlsx_zip_bounds(
    file: &mut std::fs::File,
    max_uncompressed: u64,
) -> Result<(), OcrError> {
    let mut archive = zip::ZipArchive::new(&mut *file)
        .map_err(|e| OcrError::XlsxExtraction(format!("xlsx open: {e}")))?;

    if archive.len() > MAX_XLSX_ZIP_ENTRIES {
        return Err(OcrError::XlsxExtraction(format!(
            "spreadsheet contains too many archive entries ({} > {MAX_XLSX_ZIP_ENTRIES})",
            archive.len()
        )));
    }

    let mut total_uncompressed: u64 = 0;
    for i in 0..archive.len() {
        let entry = archive
            .by_index_raw(i)
            .map_err(|e| OcrError::XlsxExtraction(format!("xlsx zip entry read: {e}")))?;
        total_uncompressed = total_uncompressed.saturating_add(entry.size());
        if total_uncompressed > max_uncompressed {
            let limit_mb = max_uncompressed / (1024 * 1024);
            return Err(OcrError::XlsxExtraction(format!(
                "spreadsheet uncompressed size exceeds {limit_mb} MB safety limit"
            )));
        }
    }

    drop(archive);
    file.seek(SeekFrom::Start(0))
        .map_err(|e| OcrError::ReadError(e.to_string()))?;
    Ok(())
}

/// Extract cell values from an `.xlsx` file using `calamine`, enforcing ZIP
/// uncompressed-size and extracted-text limits.
pub(super) fn extract_xlsx_text(path: &Path) -> Result<String, OcrError> {
    extract_xlsx_text_with_limits(path, MAX_XLSX_UNCOMPRESSED_BYTES, MAX_XLSX_EXTRACTED_BYTES)
}

pub(super) fn extract_xlsx_text_with_limits(
    path: &Path,
    max_uncompressed_bytes: u64,
    max_extracted_bytes: usize,
) -> Result<String, OcrError> {
    use calamine::{Data, Reader, Xlsx};

    let mut file = medical_security::secure_fs::open_readonly_nofollow(path)
        .map_err(|e| OcrError::ReadError(e.to_string()))?;
    validate_xlsx_zip_bounds(&mut file, max_uncompressed_bytes)?;

    let mut workbook: Xlsx<_> = Xlsx::new(BufReader::new(file))
        .map_err(|e| OcrError::XlsxExtraction(format!("xlsx open: {e}")))?;

    let mut out = String::new();
    let mut truncated = false;

    'sheets: for sheet_name in workbook.sheet_names().clone() {
        let header = format!("--- Sheet: {} ---\n", sheet_name);
        if out.len().saturating_add(header.len()) > max_extracted_bytes {
            truncated = true;
            break 'sheets;
        }
        out.push_str(&header);

        if let Ok(range) = workbook.worksheet_range(&sheet_name) {
            for row in range.rows() {
                let cells: Vec<String> = row
                    .iter()
                    .map(|cell| match cell {
                        Data::Empty => String::new(),
                        Data::String(s) => s.clone(),
                        Data::DateTime(dt) => dt.to_string(),
                        Data::DateTimeIso(s) => s.clone(),
                        Data::DurationIso(s) => s.clone(),
                        Data::Int(n) => n.to_string(),
                        Data::Float(n) => n.to_string(),
                        Data::Bool(b) => b.to_string(),
                        Data::Error(e) => format!("#ERR:{:?}", e),
                    })
                    .collect();
                let line = cells.join("\t");
                if out.len().saturating_add(line.len()).saturating_add(1) > max_extracted_bytes {
                    truncated = true;
                    break 'sheets;
                }
                out.push_str(&line);
                out.push('\n');
            }
        }
        if out.len().saturating_add(1) <= max_extracted_bytes {
            out.push('\n');
        }
    }

    let mut trimmed = out.trim().to_string();
    if truncated {
        if !trimmed.is_empty() {
            trimmed.push_str("\n\n");
        }
        trimmed.push_str(XLSX_TRUNCATION_NOTICE);
    }
    Ok(trimmed)
}

/// Per-format labels for [`run_extractor_blocking`] so the office-document
/// strategy arms share one code path with their own wording.
pub(super) struct OfficeLabels {
    /// Log/event label ("docx", "xlsx").
    pub(super) kind: &'static str,
    /// User-facing noun, mid-sentence case ("Word document", "spreadsheet").
    pub(super) noun: &'static str,
    /// Error message returned when extraction succeeded but found no content.
    pub(super) empty_msg: &'static str,
}

/// Run a synchronous office-document extractor on the blocking pool with
/// panic isolation, mapping every outcome — ok / extract-error / extractor
/// panic / join-error — to a batch entry. One bad file must NOT abort the
/// whole batch.
pub(super) async fn run_extractor_blocking(
    filename: String,
    path_str: String,
    path: &Path,
    labels: &OfficeLabels,
    extract: impl FnOnce(&Path) -> Result<String, OcrError> + Send + 'static,
) -> OcrPageResult {
    let path_buf = path.to_path_buf();
    let outcome = tokio::task::spawn_blocking(move || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| extract(&path_buf)))
    })
    .await;

    match outcome {
        Ok(Ok(Ok(text))) => {
            if text.is_empty() {
                OcrPageResult::err(filename, path_str, labels.empty_msg)
            } else {
                tracing::info!(
                    kind = labels.kind,
                    chars = text.len(),
                    "OCR: text extracted"
                );
                OcrPageResult::ok(filename, path_str, text, 1)
            }
        }
        Ok(Ok(Err(e))) => {
            tracing::warn!(
                kind = labels.kind,
                error_kind = ocr_error_category(&e),
                "OCR: extraction failed"
            );
            OcrPageResult::err(
                filename,
                path_str,
                format!("Could not read {}: {e}", labels.noun),
            )
        }
        Ok(Err(_)) => {
            tracing::warn!(kind = labels.kind, "OCR: parser panicked (corrupt file)");
            OcrPageResult::err(
                filename,
                path_str,
                format!(
                    "{} appears to be corrupt or malformed.",
                    capitalize(labels.noun)
                ),
            )
        }
        Err(e) => {
            tracing::warn!(
                kind = labels.kind,
                is_panic = e.is_panic(),
                "OCR: office extractor task failed"
            );
            OcrPageResult::err(
                filename,
                path_str,
                format!(
                    "{} processing failed unexpectedly.",
                    capitalize(labels.noun)
                ),
            )
        }
    }
}

/// First letter upper-cased (used for sentence-initial nouns in messages).
fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    format!(
        "{}{}",
        chars
            .next()
            .map(|c| c.to_ascii_uppercase())
            .unwrap_or_default(),
        chars.as_str()
    )
}
