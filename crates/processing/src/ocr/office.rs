//! Office document text extractors (`.docx`, `.xlsx`) for the OCR pipeline.
//!
//! Both extractors open user files via
//! `medical_security::secure_fs::open_readonly_nofollow` (preventing symlink
//! TOCTOU swaps), verify the opened file descriptor's size against
//! [`MAX_OCR_FILE_BYTES`], stream-verify actual decompressed ZIP sizes to block
//! spoofed-header zip bombs, stream worksheet cells in O(1) memory, and emit
//! PHI-safe logs containing only static error categories and byte counts.

use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{MAX_OCR_FILE_BYTES, OcrError, OcrPageResult, ocr_error_category};

/// Maximum decompressed bytes read from `word/document.xml` in a `.docx` file.
const MAX_DOCX_XML_BYTES: u64 = 10 * 1024 * 1024;

/// Maximum number of ZIP entries allowed inside a `.docx` archive.
const MAX_DOCX_ZIP_ENTRIES: usize = 10_000;

/// Maximum extracted text size from a `.docx` file before truncating with a
/// user-visible notice (2 MiB).
pub(super) const MAX_DOCX_EXTRACTED_BYTES: usize = 2 * 1024 * 1024;

/// Truncation notice appended when `.docx` XML or extracted text hits limits.
pub(super) const DOCX_TRUNCATION_NOTICE: &str =
    "[Truncated: Word document text exceeded the extraction limit.]";

/// Maximum total uncompressed bytes across all ZIP entries in an `.xlsx`
/// workbook before rejecting it as a potential zip bomb (50 MiB).
pub(super) const MAX_XLSX_UNCOMPRESSED_BYTES: u64 = 50 * 1024 * 1024;

/// Maximum number of ZIP entries allowed inside an `.xlsx` archive.
const MAX_XLSX_ZIP_ENTRIES: usize = 10_000;

/// Maximum extracted text size from an `.xlsx` workbook before truncating with
/// a user-visible notice (2 MiB).
pub(super) const MAX_XLSX_EXTRACTED_BYTES: usize = 2 * 1024 * 1024;

/// Maximum empty-column gap materialized as consecutive `\t` characters in a
/// single spreadsheet row; larger sparse coordinate jumps collapse to one tab.
const MAX_XLSX_EMPTY_COL_GAP: u32 = 64;

/// Truncation notice appended when `.xlsx` extracted text hits
/// [`MAX_XLSX_EXTRACTED_BYTES`].
pub(super) const XLSX_TRUNCATION_NOTICE: &str =
    "[Truncated: spreadsheet text exceeded the extraction limit.]";

/// Open an Office document via `O_NOFOLLOW` and verify its size on the opened
/// descriptor against [`MAX_OCR_FILE_BYTES`] to close size-check TOCTOU gaps.
fn open_office_file_bounded(path: &Path) -> Result<std::fs::File, OcrError> {
    let file = medical_security::secure_fs::open_readonly_nofollow(path)
        .map_err(|e| OcrError::ReadError(e.to_string()))?;
    let meta = file
        .metadata()
        .map_err(|e| OcrError::ReadError(e.to_string()))?;
    if meta.len() > MAX_OCR_FILE_BYTES {
        return Err(OcrError::FileTooLarge(meta.len(), MAX_OCR_FILE_BYTES));
    }
    Ok(file)
}

/// Trim any incomplete trailing multi-byte UTF-8 sequence from `buf` so a hard
/// byte-cap cutoff never splits a valid UTF-8 codepoint across EOF.
fn trim_incomplete_utf8_tail(buf: &[u8]) -> usize {
    let len = buf.len();
    if len == 0 {
        return 0;
    }
    let mut i = len;
    let floor = len.saturating_sub(4);
    while i > floor {
        i -= 1;
        let b = buf[i];
        if (b & 0xC0) != 0x80 {
            let expected_len = if b < 0x80 {
                1
            } else if b < 0xE0 {
                2
            } else if b < 0xF0 {
                3
            } else {
                4
            };
            return if i + expected_len > len { i } else { len };
        }
    }
    len
}

/// Bounded streaming reader for XML payloads that records when the byte cap
/// actually truncated additional unread data and trims any incomplete trailing
/// UTF-8 sequence at the cutoff boundary.
struct BoundedUtf8XmlReader<R> {
    inner: R,
    remaining: u64,
    hit_limit: Arc<AtomicBool>,
}

impl<R: Read> BoundedUtf8XmlReader<R> {
    fn new(inner: R, max_bytes: u64, hit_limit: Arc<AtomicBool>) -> Self {
        Self {
            inner,
            remaining: max_bytes,
            hit_limit,
        }
    }
}

impl<R: Read> Read for BoundedUtf8XmlReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 {
            // Probe for at least 1 extra byte so files whose exact length
            // equals `max_bytes` do not falsely set `hit_limit`.
            if !self.hit_limit.load(Ordering::Relaxed) {
                let mut probe = [0u8; 1];
                if self.inner.read(&mut probe)? > 0 {
                    self.hit_limit.store(true, Ordering::Relaxed);
                }
            }
            return Ok(0);
        }
        let max_read = (buf.len() as u64).min(self.remaining) as usize;
        let n = self.inner.read(&mut buf[..max_read])?;
        if n == 0 {
            return Ok(0);
        }
        self.remaining -= n as u64;
        if self.remaining == 0 {
            // Check whether additional bytes exist past the limit; if so, trim
            // any incomplete UTF-8 character at the boundary so the XML parser
            // finishes cleanly on valid UTF-8 instead of raising a UTF-8 error.
            let mut probe = [0u8; 1];
            if self.inner.read(&mut probe)? > 0 {
                self.hit_limit.store(true, Ordering::Relaxed);
                let safe_len = trim_incomplete_utf8_tail(&buf[..n]);
                return Ok(safe_len);
            }
        }
        Ok(n)
    }
}

/// Append `piece` to `out` without exceeding `max_bytes`, returning `true` if
/// truncated. Cuts on a valid UTF-8 char boundary when partially fitting.
fn push_bounded(out: &mut String, piece: &str, max_bytes: usize) -> bool {
    let remaining = max_bytes.saturating_sub(out.len());
    if piece.len() <= remaining {
        out.push_str(piece);
        return false;
    }
    if remaining > 0 {
        let mut cut = remaining;
        while cut > 0 && !piece.is_char_boundary(cut) {
            cut -= 1;
        }
        out.push_str(&piece[..cut]);
    }
    true
}

/// Extract text from a `.docx` file by streaming `word/document.xml` from the
/// ZIP archive and concatenating all `<w:t>` element contents, preserving
/// paragraph breaks (`<w:p>`), line breaks (`<w:br/>`, `<w:cr/>`), and tabs
/// (`<w:tab/>`).
pub(super) fn extract_docx_text(path: &Path) -> Result<String, OcrError> {
    extract_docx_text_with_limits(path, MAX_DOCX_XML_BYTES, MAX_DOCX_EXTRACTED_BYTES)
}

pub(super) fn extract_docx_text_with_limits(
    path: &Path,
    max_xml_bytes: u64,
    max_extracted_bytes: usize,
) -> Result<String, OcrError> {
    let file = open_office_file_bounded(path)?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| OcrError::DocxExtraction(format!("docx open: {e}")))?;

    if archive.len() > MAX_DOCX_ZIP_ENTRIES {
        return Err(OcrError::DocxExtraction(format!(
            "Word document contains too many archive entries ({} > {MAX_DOCX_ZIP_ENTRIES})",
            archive.len()
        )));
    }

    let zf = match archive.by_name("word/document.xml") {
        Ok(f) => f,
        Err(zip::result::ZipError::FileNotFound) => {
            return Err(OcrError::DocxExtraction(
                "docx: word/document.xml not found".into(),
            ));
        }
        Err(e) => return Err(OcrError::DocxExtraction(format!("docx read: {e}"))),
    };

    let xml_limit_hit = Arc::new(AtomicBool::new(false));
    let bounded = BoundedUtf8XmlReader::new(zf, max_xml_bytes, Arc::clone(&xml_limit_hit));

    use quick_xml::Reader;
    use quick_xml::events::Event;
    let mut reader = Reader::from_reader(BufReader::new(bounded));
    // No trimming: since quick-xml 0.41, an entity reference splits the
    // surrounding text into separate events, so trimming event edges would
    // eat spaces adjacent to entities ("pain & pressure" → "pain&pressure").
    // Whitespace between tags is skipped anyway by the `t_depth` guard below.
    reader.config_mut().trim_text(false);
    let mut out = String::new();
    let mut buf = Vec::new();
    let mut paragraph_depth: usize = 0;
    let mut t_depth: usize = 0;
    let mut truncated = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.name();
                match name.as_ref() {
                    "w:t" => t_depth += 1,
                    "w:p" => paragraph_depth += 1,
                    "w:br" | "w:cr"
                        if paragraph_depth > 0
                            && push_bounded(&mut out, "\n", max_extracted_bytes) =>
                    {
                        truncated = true;
                        break;
                    }
                    "w:tab"
                        if paragraph_depth > 0
                            && push_bounded(&mut out, "\t", max_extracted_bytes) =>
                    {
                        truncated = true;
                        break;
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let name = e.name();
                match name.as_ref() {
                    "w:br" | "w:cr"
                        if paragraph_depth > 0
                            && push_bounded(&mut out, "\n", max_extracted_bytes) =>
                    {
                        truncated = true;
                        break;
                    }
                    "w:tab"
                        if paragraph_depth > 0
                            && push_bounded(&mut out, "\t", max_extracted_bytes) =>
                    {
                        truncated = true;
                        break;
                    }
                    _ => {}
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                if name.as_ref() == "w:t" {
                    t_depth = t_depth.saturating_sub(1);
                } else if name.as_ref() == "w:p" && paragraph_depth > 0 {
                    paragraph_depth -= 1;
                    if push_bounded(&mut out, "\n", max_extracted_bytes) {
                        truncated = true;
                        break;
                    }
                }
            }
            Ok(Event::Text(e)) if t_depth > 0 => {
                if push_bounded(&mut out, e.as_ref(), max_extracted_bytes) {
                    truncated = true;
                    break;
                }
            }
            Ok(Event::GeneralRef(e)) if t_depth > 0 => {
                if let Some(text) = resolve_xml_entity(e.as_ref())
                    && push_bounded(&mut out, &text, max_extracted_bytes)
                {
                    truncated = true;
                    break;
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => {
                if xml_limit_hit.load(Ordering::Relaxed) {
                    truncated = true;
                } else {
                    // PHI hygiene: never log quick_xml error strings which may embed
                    // offending XML text fragments from patient documents.
                    tracing::warn!(
                        kind = "docx",
                        error_kind = "xml_parse",
                        "OCR: docx XML parse error, partial extraction"
                    );
                }
                break;
            }
            _ => {}
        }
        buf.clear();
    }

    if xml_limit_hit.load(Ordering::Relaxed) {
        truncated = true;
    }

    let mut trimmed = out.trim().to_string();
    if truncated {
        if !trimmed.is_empty() {
            trimmed.push_str("\n\n");
        }
        trimmed.push_str(DOCX_TRUNCATION_NOTICE);
    }
    Ok(trimmed)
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

/// Pre-check an `.xlsx` ZIP archive's entry count and ACTUAL decompressed byte
/// total (not just the spoofable central-directory `entry.size()` header) to
/// reject zip bombs before handing the verified handle to `calamine`.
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

    let limit_err = || {
        let limit_mb = max_uncompressed / (1024 * 1024);
        OcrError::XlsxExtraction(format!(
            "spreadsheet uncompressed size exceeds {limit_mb} MB safety limit"
        ))
    };

    let mut total_uncompressed: u64 = 0;
    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| OcrError::XlsxExtraction(format!("xlsx zip entry read: {e}")))?;
        // Fast-reject honest headers that already exceed the cap.
        if total_uncompressed.saturating_add(entry.size()) > max_uncompressed {
            return Err(limit_err());
        }
        // Stream-verify actual decompressed bytes because `zip` 8.x/9.x's
        // DEFLATE decoder does not stop at a spoofed header `uncompressed_size`.
        let remaining = max_uncompressed.saturating_sub(total_uncompressed);
        let actual = std::io::copy(
            &mut entry.take(remaining.saturating_add(1)),
            &mut std::io::sink(),
        )
        .map_err(|e| OcrError::XlsxExtraction(format!("xlsx zip entry read: {e}")))?;
        total_uncompressed = total_uncompressed.saturating_add(actual);
        if total_uncompressed > max_uncompressed {
            return Err(limit_err());
        }
    }

    drop(archive);
    file.seek(SeekFrom::Start(0))
        .map_err(|e| OcrError::ReadError(e.to_string()))?;
    Ok(())
}

/// Format a streamed `calamine::DataRef` cell value into `dst`.
fn format_xlsx_cell_ref(cell: &calamine::DataRef<'_>, dst: &mut String) {
    use calamine::DataRef;
    use std::fmt::Write;
    match cell {
        DataRef::Empty => {}
        DataRef::String(s) => dst.push_str(s),
        DataRef::SharedString(s) => dst.push_str(s),
        DataRef::DateTime(dt) => {
            let _ = write!(dst, "{dt}");
        }
        DataRef::DateTimeIso(s) | DataRef::DurationIso(s) => dst.push_str(s),
        DataRef::Int(n) => {
            let _ = write!(dst, "{n}");
        }
        DataRef::Float(n) => {
            let _ = write!(dst, "{n}");
        }
        DataRef::Bool(b) => {
            let _ = write!(dst, "{b}");
        }
        DataRef::Error(e) => {
            let _ = write!(dst, "#ERR:{e:?}");
        }
    }
}

/// Extract cell values from an `.xlsx` file using `calamine`'s streaming
/// `worksheet_cells_reader` (O(1) memory regardless of sparse coordinates),
/// enforcing real decompressed ZIP size and extracted-text limits.
pub(super) fn extract_xlsx_text(path: &Path) -> Result<String, OcrError> {
    extract_xlsx_text_with_limits(path, MAX_XLSX_UNCOMPRESSED_BYTES, MAX_XLSX_EXTRACTED_BYTES)
}

pub(super) fn extract_xlsx_text_with_limits(
    path: &Path,
    max_uncompressed_bytes: u64,
    max_extracted_bytes: usize,
) -> Result<String, OcrError> {
    use calamine::{DataRef, Reader, Xlsx, XlsxError};

    let mut file = open_office_file_bounded(path)?;
    validate_xlsx_zip_bounds(&mut file, max_uncompressed_bytes)?;

    let mut workbook: Xlsx<_> = Xlsx::new(BufReader::new(file))
        .map_err(|e| OcrError::XlsxExtraction(format!("xlsx open: {e}")))?;

    let mut out = String::new();
    let mut truncated = false;
    let mut cell_buf = String::new();

    'sheets: for sheet_name in workbook.sheet_names().clone() {
        let header = format!("--- Sheet: {} ---\n", sheet_name);
        if out.len().saturating_add(header.len()) > max_extracted_bytes {
            truncated = true;
            break 'sheets;
        }
        out.push_str(&header);

        let mut reader = match workbook.worksheet_cells_reader(&sheet_name) {
            Ok(r) => r,
            Err(XlsxError::NotAWorksheet(_)) => {
                if out.len().saturating_add(1) <= max_extracted_bytes {
                    out.push('\n');
                }
                continue;
            }
            Err(_) => {
                tracing::warn!(
                    kind = "xlsx",
                    error_kind = "sheet_open",
                    "OCR: worksheet could not be opened"
                );
                let notice = "[Worksheet could not be read.]\n";
                if out.len().saturating_add(notice.len()) > max_extracted_bytes {
                    truncated = true;
                    break 'sheets;
                }
                out.push_str(notice);
                if out.len().saturating_add(1) <= max_extracted_bytes {
                    out.push('\n');
                }
                continue;
            }
        };

        let mut current_row: Option<u32> = None;
        let mut last_col: u32 = 0;
        let mut row_buf = String::new();

        loop {
            match reader.next_cell() {
                Ok(Some(cell)) => {
                    if matches!(cell.get_value(), DataRef::Empty) {
                        continue;
                    }
                    let (row, col) = cell.get_position();
                    if let Some(prev_row) = current_row {
                        if row != prev_row {
                            if out.len().saturating_add(row_buf.len()).saturating_add(1)
                                > max_extracted_bytes
                            {
                                truncated = true;
                                break 'sheets;
                            }
                            out.push_str(&row_buf);
                            out.push('\n');
                            row_buf.clear();
                            current_row = Some(row);
                            last_col = col;
                        } else if col > last_col {
                            let gap = col - last_col;
                            let tabs = if gap <= MAX_XLSX_EMPTY_COL_GAP {
                                gap as usize
                            } else {
                                1
                            };
                            if out.len().saturating_add(row_buf.len()).saturating_add(tabs)
                                > max_extracted_bytes
                            {
                                truncated = true;
                                break 'sheets;
                            }
                            for _ in 0..tabs {
                                row_buf.push('\t');
                            }
                            last_col = col;
                        } else if !row_buf.is_empty() {
                            if out.len().saturating_add(row_buf.len()).saturating_add(1)
                                > max_extracted_bytes
                            {
                                truncated = true;
                                break 'sheets;
                            }
                            row_buf.push('\t');
                        }
                    } else {
                        current_row = Some(row);
                        last_col = col;
                    }

                    cell_buf.clear();
                    format_xlsx_cell_ref(cell.get_value(), &mut cell_buf);
                    if out
                        .len()
                        .saturating_add(row_buf.len())
                        .saturating_add(cell_buf.len())
                        .saturating_add(1)
                        > max_extracted_bytes
                    {
                        truncated = true;
                        break 'sheets;
                    }
                    row_buf.push_str(&cell_buf);
                }
                Ok(None) => {
                    if !row_buf.is_empty() {
                        if out.len().saturating_add(row_buf.len()).saturating_add(1)
                            > max_extracted_bytes
                        {
                            truncated = true;
                            break 'sheets;
                        }
                        out.push_str(&row_buf);
                        out.push('\n');
                    }
                    break;
                }
                Err(_) => {
                    tracing::warn!(
                        kind = "xlsx",
                        error_kind = "sheet_read",
                        "OCR: worksheet cell read error"
                    );
                    if !row_buf.is_empty()
                        && out.len().saturating_add(row_buf.len()).saturating_add(1)
                            <= max_extracted_bytes
                    {
                        out.push_str(&row_buf);
                        out.push('\n');
                    }
                    let notice = "[Worksheet could not be fully read.]\n";
                    if out.len().saturating_add(notice.len()) > max_extracted_bytes {
                        truncated = true;
                        break 'sheets;
                    }
                    out.push_str(notice);
                    break;
                }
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
