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

/// Upper exclusive Excel serial date bound for the 1900 date system (`9999-12-31` = `2_958_465`).
const EXCEL_MAX_SERIAL_1900_EXCLUSIVE: f64 = 2_958_466.0;

/// Last valid whole-day serial in the 1900 date system (`9999-12-31`).
const EXCEL_MAX_SERIAL_1900_LAST_DAY: f64 = 2_958_465.0;

/// Upper exclusive Excel serial date bound for the 1904 date system (`9999-12-31` = `2_957_003`).
const EXCEL_MAX_SERIAL_1904_EXCLUSIVE: f64 = 2_957_004.0;

/// Last valid whole-day serial in the 1904 date system (`9999-12-31`).
const EXCEL_MAX_SERIAL_1904_LAST_DAY: f64 = 2_957_003.0;

/// Seconds per Excel serial day.
const EXCEL_SECONDS_PER_DAY: f64 = 86_400.0;

/// Maximum absolute duration in days before degrading to the raw serial number
/// (~27 million years; keeps `days * 86_400.0` exact inside `f64` and well below `i64::MAX`).
const EXCEL_MAX_DURATION_DAYS: f64 = 1e10;

/// Whether an Excel date/time number format carries date tokens, time-only
/// tokens, or could not be distinguished (e.g. locale-only East Asian IDs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NumberFormatKind {
    TimeOnly,
    HasDate,
    Unknown,
}

/// Inspect a `calamine::NumberFormat` to distinguish time-only formats
/// (`h:mm`, `h:mm:ss`, `h:mm AM/PM`, `mm:ss`) from formats with calendar date
/// components (`yyyy-mm-dd`, `mm-dd-yy`, `m/d/yy h:mm`).
///
/// Only inspects the first format section (before `;`) and skips quoted text,
/// escaped/fill/width literals (`\`, `_`, `*`), and `[...]` brackets.
fn classify_number_format(nf: &calamine::NumberFormat) -> NumberFormatKind {
    if nf.format_code.eq_ignore_ascii_case("general") {
        return match nf.format_id {
            Some(14..=17 | 22) => NumberFormatKind::HasDate,
            Some(18..=21 | 45 | 47) => NumberFormatKind::TimeOnly,
            _ => NumberFormatKind::Unknown,
        };
    }

    let format = nf.format_code.as_str();
    let mut escaped = false;
    let mut in_quotes = false;
    let mut brackets: u8 = 0;
    let mut ap = false;
    let mut a_run: u8 = 0;
    let mut skip: u8 = 0;
    let mut has_date = false;
    let mut has_time = false;
    let mut has_m = false;

    for (i, ch) in format.char_indices() {
        if skip > 0 {
            skip -= 1;
            continue;
        }
        if !escaped && !in_quotes && brackets == 0 && ch.eq_ignore_ascii_case(&'a') {
            a_run = a_run.saturating_add(1);
            if a_run == 3 {
                // `aaa` / `aaaa` is day-of-week.
                has_date = true;
            }
        } else {
            a_run = 0;
        }

        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes {
            if ch == '"' {
                in_quotes = false;
            }
            continue;
        }

        match ch {
            '"' => {
                in_quotes = true;
                ap = false;
            }
            '_' | '\\' | '*' => {
                escaped = true;
                ap = false;
            }
            ';' => break, // Only classify the primary (positive) format section.
            '[' => {
                brackets = brackets.saturating_add(1);
                ap = false;
            }
            ']' => {
                brackets = brackets.saturating_sub(1);
                ap = false;
            }
            _ if brackets > 0 => {}
            'a' | 'A' => {
                ap = true;
            }
            'p' | 'P' | 'm' | 'M' | '/' if ap => {
                // `AM/PM` or `A/P` clock indicator.
                has_time = true;
                ap = false;
            }
            'm' | 'M' => {
                // Standalone month token (`m`/`mm`/`mmm`/`mmmm`/`mmmmm`);
                // minutes when paired with `h`/`s` (`has_time` takes precedence
                // below when no explicit date token is present).
                has_m = true;
                ap = false;
            }
            'y' | 'Y' | 'd' | 'D' | 'b' | 'B' => {
                has_date = true;
                ap = false;
            }
            'h' | 'H' | 's' | 'S' => {
                has_time = true;
                ap = false;
            }
            'g' | 'G'
                if format
                    .get(i..i + 7)
                    .is_some_and(|w| w.eq_ignore_ascii_case("general")) =>
            {
                skip = 6;
                ap = false;
            }
            'e' | 'E' if !format[i + 1..].starts_with(['+', '-']) => {
                has_date = true;
                ap = false;
            }
            'g' | 'G' => {
                has_date = true;
                ap = false;
            }
            _ => {
                ap = false;
            }
        }
    }

    if has_date {
        NumberFormatKind::HasDate
    } else if has_time {
        NumberFormatKind::TimeOnly
    } else if has_m {
        NumberFormatKind::HasDate
    } else {
        NumberFormatKind::Unknown
    }
}

/// Format an Excel duration (`ExcelDateTimeType::TimeDelta`, stored in days)
/// as elapsed `HH:MM:SS` (or `-HH:MM:SS` for negative durations, allowing
/// `HH >= 24`). Degrades gracefully to the raw numeric value on non-finite or
/// overflow values.
fn format_excel_duration(days: f64, dst: &mut String) {
    use std::fmt::Write;
    if !days.is_finite() || days.abs() > EXCEL_MAX_DURATION_DAYS {
        let _ = write!(dst, "{days}");
        return;
    }
    let total_secs = (days * EXCEL_SECONDS_PER_DAY).round() as i64;
    let negative = total_secs < 0;
    let abs_secs = total_secs.unsigned_abs();
    let hours = abs_secs / 3600;
    let mins = (abs_secs % 3600) / 60;
    let secs = abs_secs % 60;
    if negative {
        let _ = write!(dst, "-{hours:02}:{mins:02}:{secs:02}");
    } else {
        let _ = write!(dst, "{hours:02}:{mins:02}:{secs:02}");
    }
}

/// Format a `calamine::ExcelDateTime` into a human-readable ISO-style date
/// (`YYYY-MM-DD`), datetime (`YYYY-MM-DD HH:MM:SS`), time-of-day (`HH:MM:SS`),
/// or elapsed duration (`[+-]HH:MM:SS`).
///
/// Handles both Excel's 1900 date system (including serial `60` = `1900-02-29`,
/// the Excel 1900 leap-year bug) and macOS Excel's 1904 date system. Non-finite
/// or out-of-range serials degrade gracefully to the raw numeric value instead
/// of panicking or clamping to a fabricated boundary date.
fn format_excel_datetime(
    dt: &calamine::ExcelDateTime,
    num_fmt: Option<&calamine::NumberFormat>,
    is_1904: Option<bool>,
    dst: &mut String,
) {
    use std::fmt::Write;

    if dt.is_duration() {
        format_excel_duration(dt.as_f64(), dst);
        return;
    }

    let val = dt.as_f64();
    let max_exclusive = match is_1904 {
        Some(true) => EXCEL_MAX_SERIAL_1904_EXCLUSIVE,
        _ => EXCEL_MAX_SERIAL_1900_EXCLUSIVE,
    };
    if !val.is_finite() || val < 0.0 || val >= max_exclusive {
        let _ = write!(dst, "{val}");
        return;
    }

    let (year, month, day, hour, min, sec, _) = dt.to_ymd_hms_milli();

    // When `is_1904` was not supplied explicitly, detect a 1904-epoch value
    // that `to_ymd_hms_milli` silently clamped to `9999-12-31`: in the 1900
    // epoch, serials in `[2_957_004, 2_958_465)` map to years 9995..9999-12-30.
    if is_1904.is_none()
        && (EXCEL_MAX_SERIAL_1904_EXCLUSIVE..EXCEL_MAX_SERIAL_1900_LAST_DAY).contains(&val)
        && (year, month, day) == (9999, 12, 31)
    {
        let _ = write!(dst, "{val}");
        return;
    }

    // Sub-millisecond rollover at `9999-12-31 23:59:59.9996+` rounds up to day
    // `last_day + 1`, which calamine clamps back to `9999-12-31 00:00:00`
    // (a silent 24h backward jump). Degrade gracefully to the raw serial.
    let last_day = match is_1904 {
        Some(true) => EXCEL_MAX_SERIAL_1904_LAST_DAY,
        Some(false) => EXCEL_MAX_SERIAL_1900_LAST_DAY,
        None => {
            if (year, month, day) == (9999, 12, 31) && val < EXCEL_MAX_SERIAL_1904_EXCLUSIVE {
                EXCEL_MAX_SERIAL_1904_LAST_DAY
            } else {
                EXCEL_MAX_SERIAL_1900_LAST_DAY
            }
        }
    };
    if val >= last_day && val.fract() > 0.5 && (hour, min, sec) == (0, 0, 0) {
        let _ = write!(dst, "{val}");
        return;
    }

    let time_only = if val < 1.0 {
        let epoch_is_1904 = is_1904.unwrap_or(year >= 1904);
        if !epoch_is_1904 {
            // In the 1900 date system, day 0 has no real calendar date
            // (Excel displays "1900-01-00"), so serials in [0, 1) are always
            // time-of-day values.
            true
        } else {
            let format_kind = num_fmt.map_or(NumberFormatKind::Unknown, classify_number_format);
            match format_kind {
                NumberFormatKind::HasDate => false,
                NumberFormatKind::TimeOnly => true,
                // Without style metadata in 1904 mode, 0.0 is the epoch date
                // 1904-01-01 while fractional values (0 < val < 1) are times.
                NumberFormatKind::Unknown => val > 0.0,
            }
        }
    } else {
        false
    };

    if time_only {
        let _ = write!(dst, "{hour:02}:{min:02}:{sec:02}");
    } else if hour == 0 && min == 0 && sec == 0 {
        let _ = write!(dst, "{year:04}-{month:02}-{day:02}");
    } else {
        let _ = write!(
            dst,
            "{year:04}-{month:02}-{day:02} {hour:02}:{min:02}:{sec:02}"
        );
    }
}

/// Format a streamed `calamine::DataRef` cell value into `dst`.
fn format_xlsx_cell_ref(
    cell: &calamine::DataRef<'_>,
    num_fmt: Option<&calamine::NumberFormat>,
    is_1904: Option<bool>,
    dst: &mut String,
) {
    use calamine::DataRef;
    use std::fmt::Write;
    match cell {
        DataRef::Empty => {}
        DataRef::String(s) => dst.push_str(s),
        DataRef::SharedString(s) => dst.push_str(s),
        DataRef::DateTime(dt) => {
            format_excel_datetime(dt, num_fmt, is_1904, dst);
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
    let is_1904 = workbook.has_1904_epoch();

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
            match reader.next_cell_with_style_id() {
                Ok(Some((cell, style_id))) => {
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

                    let num_fmt = reader
                        .styles()
                        .get(style_id)
                        .and_then(|s| s.number_format.as_ref());
                    cell_buf.clear();
                    format_xlsx_cell_ref(cell.get_value(), num_fmt, Some(is_1904), &mut cell_buf);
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

#[cfg(test)]
mod tests {
    use super::*;
    use calamine::{DataRef, ExcelDateTime, ExcelDateTimeType};

    fn fmt_cell(cell: &DataRef<'_>) -> String {
        let mut s = String::new();
        format_xlsx_cell_ref(cell, None, None, &mut s);
        s
    }

    fn fmt_dt(val: f64, kind: ExcelDateTimeType, is_1904: bool) -> String {
        let dt = ExcelDateTime::new(val, kind, is_1904);
        let mut s = String::new();
        format_excel_datetime(&dt, None, Some(is_1904), &mut s);
        s
    }

    #[test]
    fn formats_1900_pure_dates_including_leap_bug_and_clinical_dates() {
        // Before March 1, 1900
        assert_eq!(
            fmt_dt(1.0, ExcelDateTimeType::DateTime, false),
            "1900-01-01"
        );
        assert_eq!(
            fmt_dt(59.0, ExcelDateTimeType::DateTime, false),
            "1900-02-28"
        );
        // Excel's infamous 1900 leap-year bug: serial 60 = 1900-02-29
        assert_eq!(
            fmt_dt(60.0, ExcelDateTimeType::DateTime, false),
            "1900-02-29"
        );
        // After March 1, 1900
        assert_eq!(
            fmt_dt(61.0, ExcelDateTimeType::DateTime, false),
            "1900-03-01"
        );
        assert_eq!(
            fmt_dt(366.0, ExcelDateTimeType::DateTime, false),
            "1900-12-31"
        );
        assert_eq!(
            fmt_dt(367.0, ExcelDateTimeType::DateTime, false),
            "1901-01-01"
        );

        // Unix epoch & modern clinical dates (DOBs, lab dates, leap day)
        assert_eq!(
            fmt_dt(25569.0, ExcelDateTimeType::DateTime, false),
            "1970-01-01"
        );
        assert_eq!(
            fmt_dt(21287.0, ExcelDateTimeType::DateTime, false),
            "1958-04-12"
        );
        assert_eq!(
            fmt_dt(45123.0, ExcelDateTimeType::DateTime, false),
            "2023-07-16"
        );
        assert_eq!(
            fmt_dt(45351.0, ExcelDateTimeType::DateTime, false),
            "2024-02-29"
        );
        assert_eq!(
            fmt_dt(46096.0, ExcelDateTimeType::DateTime, false),
            "2026-03-15"
        );

        // Upper boundary of Excel's 1900 date range
        assert_eq!(
            fmt_dt(2_958_465.0, ExcelDateTimeType::DateTime, false),
            "9999-12-31"
        );
    }

    #[test]
    fn formats_datetimes_with_fractional_day_components() {
        assert_eq!(
            fmt_dt(45123.5, ExcelDateTimeType::DateTime, false),
            "2023-07-16 12:00:00"
        );
        assert_eq!(
            fmt_dt(45123.375, ExcelDateTimeType::DateTime, false),
            "2023-07-16 09:00:00"
        );
        let hms = 45123.0 + (14.0 * 3600.0 + 30.0 * 60.0 + 15.0) / 86_400.0;
        assert_eq!(
            fmt_dt(hms, ExcelDateTimeType::DateTime, false),
            "2023-07-16 14:30:15"
        );
        // End-of-day rounding rolls cleanly to midnight of the next day (never 24:00:00)
        assert_eq!(
            fmt_dt(44926.9999999999, ExcelDateTimeType::DateTime, false),
            "2023-01-01"
        );
        assert_eq!(
            fmt_dt(45123.99998842592, ExcelDateTimeType::DateTime, false),
            "2023-07-16 23:59:59"
        );
    }

    #[test]
    fn formats_time_only_and_duration_values() {
        // Time-only serials (< 1.0) in 1900 system never emit bogus 1899-12-31
        assert_eq!(fmt_dt(0.0, ExcelDateTimeType::DateTime, false), "00:00:00");
        assert_eq!(fmt_dt(0.5, ExcelDateTimeType::DateTime, false), "12:00:00");
        assert_eq!(fmt_dt(0.75, ExcelDateTimeType::DateTime, false), "18:00:00");
        let t_1430 = (14.0 * 3600.0 + 30.0 * 60.0) / 86_400.0;
        assert_eq!(
            fmt_dt(t_1430, ExcelDateTimeType::DateTime, false),
            "14:30:00"
        );
        assert_eq!(
            fmt_dt(0.99998842592, ExcelDateTimeType::DateTime, false),
            "23:59:59"
        );
        assert_eq!(
            fmt_dt(0.9999999999, ExcelDateTimeType::DateTime, false),
            "00:00:00"
        );

        // Elapsed durations (TimeDelta, e.g. [h]:mm:ss)
        assert_eq!(fmt_dt(0.0, ExcelDateTimeType::TimeDelta, false), "00:00:00");
        assert_eq!(fmt_dt(0.5, ExcelDateTimeType::TimeDelta, false), "12:00:00");
        assert_eq!(fmt_dt(1.0, ExcelDateTimeType::TimeDelta, false), "24:00:00");
        assert_eq!(fmt_dt(1.5, ExcelDateTimeType::TimeDelta, false), "36:00:00");
        assert_eq!(
            fmt_dt(0.0625, ExcelDateTimeType::TimeDelta, false),
            "01:30:00"
        );
        assert_eq!(
            fmt_dt(-0.5, ExcelDateTimeType::TimeDelta, false),
            "-12:00:00"
        );
        assert_eq!(
            fmt_dt(-1.25, ExcelDateTimeType::TimeDelta, true),
            "-30:00:00"
        );
    }

    #[test]
    fn formats_1904_macos_date_system() {
        // 1904 epoch start
        assert_eq!(fmt_dt(0.0, ExcelDateTimeType::DateTime, true), "1904-01-01");
        assert_eq!(fmt_dt(1.0, ExcelDateTimeType::DateTime, true), "1904-01-02");
        // 2023-07-16 in 1904 system = 45123 - 1462 = 43661
        assert_eq!(
            fmt_dt(43661.0, ExcelDateTimeType::DateTime, true),
            "2023-07-16"
        );
        assert_eq!(
            fmt_dt(43661.5, ExcelDateTimeType::DateTime, true),
            "2023-07-16 12:00:00"
        );
        // 2024-02-29 in 1904 system = 45351 - 1462 = 43889
        assert_eq!(
            fmt_dt(43889.0, ExcelDateTimeType::DateTime, true),
            "2024-02-29"
        );
        // Upper boundary of 1904 date range
        assert_eq!(
            fmt_dt(2_957_003.0, ExcelDateTimeType::DateTime, true),
            "9999-12-31"
        );
        // Fractional < 1.0 without date style metadata formats as time-of-day
        assert_eq!(fmt_dt(0.5, ExcelDateTimeType::DateTime, true), "12:00:00");
    }

    #[test]
    fn invalid_and_out_of_range_serials_degrade_gracefully() {
        for bad in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            -1.0,
            -100.5,
            2_958_466.0,
            1e20,
            f64::MAX,
        ] {
            let dt = ExcelDateTime::new(bad, ExcelDateTimeType::DateTime, false);
            let out = fmt_cell(&DataRef::DateTime(dt));
            assert_eq!(out, format!("{bad}"), "bad 1900 DateTime serial {bad}");
        }

        // 1904 upper bound overflow (both with and without explicit is_1904 hint)
        let overflow_1904 = ExcelDateTime::new(2_957_004.0, ExcelDateTimeType::DateTime, true);
        assert_eq!(fmt_cell(&DataRef::DateTime(overflow_1904)), "2957004");
        assert_eq!(
            fmt_dt(2_957_004.0, ExcelDateTimeType::DateTime, true),
            "2957004"
        );
        assert_eq!(fmt_dt(-1.0, ExcelDateTimeType::DateTime, true), "-1");

        // Non-finite or huge durations degrade to raw float without panicking
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e20, -1e20] {
            let dt = ExcelDateTime::new(bad, ExcelDateTimeType::TimeDelta, false);
            let out = fmt_cell(&DataRef::DateTime(dt));
            assert_eq!(out, format!("{bad}"), "bad TimeDelta serial {bad}");
        }
    }

    #[test]
    fn non_date_numbers_remain_numeric() {
        assert_eq!(fmt_cell(&DataRef::Int(45123)), "45123");
        assert_eq!(fmt_cell(&DataRef::Float(45123.0)), "45123");
        assert_eq!(fmt_cell(&DataRef::Float(45123.5)), "45123.5");
        assert_eq!(fmt_cell(&DataRef::Float(0.5)), "0.5");
        assert_eq!(
            fmt_cell(&DataRef::DateTimeIso("2025-01-10".to_string())),
            "2025-01-10"
        );
        assert_eq!(
            fmt_cell(&DataRef::DurationIso("PT1H30M".to_string())),
            "PT1H30M"
        );
    }

    /// Build a minimal `.xlsx` archive with `xl/styles.xml`, optional
    /// `date1904="1"`, and arbitrary raw `<row>...</row>` XML so end-to-end
    /// tests can exercise real `calamine` style + date parsing.
    fn write_styled_xlsx(path: &Path, is_1904: bool, styles_xml: &str, sheet_rows_xml: &str) {
        use std::io::Write;
        let file = std::fs::File::create(path).expect("create xlsx");
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();

        zip.start_file("[Content_Types].xml", opts).unwrap();
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>"#,
        )
        .unwrap();

        zip.start_file("_rels/.rels", opts).unwrap();
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#,
        )
        .unwrap();

        let workbook_pr = if is_1904 {
            r#"<workbookPr date1904="1"/>"#
        } else {
            r#"<workbookPr/>"#
        };
        let wb_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  {workbook_pr}
  <sheets><sheet name="Labs" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#
        );
        zip.start_file("xl/workbook.xml", opts).unwrap();
        zip.write_all(wb_xml.as_bytes()).unwrap();

        zip.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>"#,
        )
        .unwrap();

        zip.start_file("xl/styles.xml", opts).unwrap();
        zip.write_all(styles_xml.as_bytes()).unwrap();

        let sheet_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>{sheet_rows_xml}</sheetData>
</worksheet>"#
        );
        zip.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
        zip.write_all(sheet_xml.as_bytes()).unwrap();
        zip.finish().unwrap();
    }

    const TEST_STYLES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <numFmts count="4">
    <numFmt numFmtId="164" formatCode="yyyy-mm-dd"/>
    <numFmt numFmtId="165" formatCode="dd/mm/yyyy hh:mm:ss"/>
    <numFmt numFmtId="166" formatCode="[h]:mm"/>
    <numFmt numFmtId="167" formatCode="0.00E+00"/>
  </numFmts>
  <cellXfs count="10">
    <xf numFmtId="0"/>
    <xf numFmtId="14"/>
    <xf numFmtId="22"/>
    <xf numFmtId="21"/>
    <xf numFmtId="46"/>
    <xf numFmtId="164"/>
    <xf numFmtId="165"/>
    <xf numFmtId="166"/>
    <xf numFmtId="2"/>
    <xf numFmtId="167"/>
  </cellXfs>
</styleSheet>"#;

    #[test]
    fn extract_xlsx_text_formats_dates_datetimes_times_durations_and_preserves_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let xlsx = dir.path().join("dates_1900.xlsx");

        // Style indices from TEST_STYLES_XML:
        // 0 = General, 1 = builtin 14 (mm-dd-yy), 2 = builtin 22 (m/d/yy h:mm),
        // 3 = builtin 21 (h:mm:ss), 4 = builtin 46 ([h]:mm:ss),
        // 5 = custom yyyy-mm-dd, 6 = custom dd/mm/yyyy hh:mm:ss,
        // 7 = custom [h]:mm, 8 = builtin 2 (0.00), 9 = custom 0.00E+00
        let rows = r#"
<row r="1">
  <c r="A1" t="inlineStr"><is><t>BuiltinDate</t></is></c>
  <c r="B1" s="1"><v>45123</v></c>
</row>
<row r="2">
  <c r="A2" t="inlineStr"><is><t>BuiltinDateTime</t></is></c>
  <c r="B2" s="2"><v>45123.604166666664</v></c>
</row>
<row r="3">
  <c r="A3" t="inlineStr"><is><t>BuiltinTime</t></is></c>
  <c r="B3" s="3"><v>0.3854166666666667</v></c>
</row>
<row r="4">
  <c r="A4" t="inlineStr"><is><t>BuiltinDuration</t></is></c>
  <c r="B4" s="4"><v>1.5</v></c>
</row>
<row r="5">
  <c r="A5" t="inlineStr"><is><t>CustomDOB</t></is></c>
  <c r="B5" s="5"><v>21287</v></c>
</row>
<row r="6">
  <c r="A6" t="inlineStr"><is><t>CustomDateTime</t></is></c>
  <c r="B6" s="6"><v>45351.364930555556</v></c>
</row>
<row r="7">
  <c r="A7" t="inlineStr"><is><t>CustomDuration</t></is></c>
  <c r="B7" s="7"><v>1.0625</v></c>
</row>
<row r="8">
  <c r="A8" t="inlineStr"><is><t>FormulaDate</t></is></c>
  <c r="B8" s="5"><f>DATE(2023,7,16)</f><v>45123</v></c>
</row>
<row r="9">
  <c r="A9" t="inlineStr"><is><t>IsoDate</t></is></c>
  <c r="B9" t="d"><v>2025-01-10</v></c>
</row>
<row r="10">
  <c r="A10" t="inlineStr"><is><t>PlainNumber</t></is></c>
  <c r="B10" s="0"><v>45123</v></c>
  <c r="C10" s="8"><v>45123.5</v></c>
  <c r="D10" s="9"><v>45123</v></c>
  <c r="E10"><v>45123</v></c>
</row>"#;

        write_styled_xlsx(&xlsx, false, TEST_STYLES_XML, rows);
        let text = extract_xlsx_text(&xlsx).expect("extract styled 1900 xlsx");

        assert!(text.contains("BuiltinDate\t2023-07-16\n"), "got:\n{text}");
        assert!(
            text.contains("BuiltinDateTime\t2023-07-16 14:30:00\n"),
            "got:\n{text}"
        );
        assert!(text.contains("BuiltinTime\t09:15:00\n"), "got:\n{text}");
        assert!(text.contains("BuiltinDuration\t36:00:00\n"), "got:\n{text}");
        assert!(text.contains("CustomDOB\t1958-04-12\n"), "got:\n{text}");
        assert!(
            text.contains("CustomDateTime\t2024-02-29 08:45:30\n"),
            "got:\n{text}"
        );
        assert!(text.contains("CustomDuration\t25:30:00\n"), "got:\n{text}");
        assert!(text.contains("FormulaDate\t2023-07-16\n"), "got:\n{text}");
        assert!(text.contains("IsoDate\t2025-01-10\n"), "got:\n{text}");
        assert!(
            text.contains("PlainNumber\t45123\t45123.5\t45123\t45123"),
            "non-date numbers must stay numeric; got:\n{text}"
        );
    }

    #[test]
    fn extract_xlsx_text_handles_1904_macos_date_system_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let xlsx = dir.path().join("dates_1904.xlsx");

        let rows = r#"
<row r="1">
  <c r="A1" t="inlineStr"><is><t>Date1904</t></is></c>
  <c r="B1" s="1"><v>43661</v></c>
</row>
<row r="2">
  <c r="A2" t="inlineStr"><is><t>DateTime1904</t></is></c>
  <c r="B2" s="2"><v>43661.5</v></c>
</row>
<row r="3">
  <c r="A3" t="inlineStr"><is><t>EpochDate</t></is></c>
  <c r="B3" s="5"><v>0</v></c>
</row>
<row r="4">
  <c r="A4" t="inlineStr"><is><t>EpochDateTime</t></is></c>
  <c r="B4" s="2"><v>0.5</v></c>
</row>
<row r="5">
  <c r="A5" t="inlineStr"><is><t>TimeOnlyZero</t></is></c>
  <c r="B5" s="3"><v>0</v></c>
</row>
<row r="6">
  <c r="A6" t="inlineStr"><is><t>TimeOnlyNoon</t></is></c>
  <c r="B6" s="3"><v>0.5</v></c>
</row>
<row r="7">
  <c r="A7" t="inlineStr"><is><t>PlainNumber</t></is></c>
  <c r="B7" s="0"><v>43661</v></c>
</row>"#;

        write_styled_xlsx(&xlsx, true, TEST_STYLES_XML, rows);
        let text = extract_xlsx_text(&xlsx).expect("extract styled 1904 xlsx");

        assert!(text.contains("Date1904\t2023-07-16\n"), "got:\n{text}");
        assert!(
            text.contains("DateTime1904\t2023-07-16 12:00:00\n"),
            "got:\n{text}"
        );
        assert!(text.contains("EpochDate\t1904-01-01\n"), "got:\n{text}");
        assert!(
            text.contains("EpochDateTime\t1904-01-01 12:00:00\n"),
            "got:\n{text}"
        );
        assert!(text.contains("TimeOnlyZero\t00:00:00\n"), "got:\n{text}");
        assert!(text.contains("TimeOnlyNoon\t12:00:00\n"), "got:\n{text}");
        assert!(
            text.contains("PlainNumber\t43661"),
            "non-date number must stay numeric; got:\n{text}"
        );
    }

    #[test]
    fn classifies_date_and_time_only_number_formats() {
        let nf = |code: &str, id: Option<u32>| {
            let mut f = calamine::NumberFormat::default();
            f.format_code = code.to_string();
            f.format_id = id;
            f
        };

        assert_eq!(
            classify_number_format(&nf("yyyy-mm-dd", Some(164))),
            NumberFormatKind::HasDate
        );
        assert_eq!(
            classify_number_format(&nf("m/d/yy h:mm", Some(22))),
            NumberFormatKind::HasDate
        );
        assert_eq!(
            classify_number_format(&nf("aaaa h:mm", Some(164))),
            NumberFormatKind::HasDate
        );
        assert_eq!(
            classify_number_format(&nf("h:mm:ss", Some(21))),
            NumberFormatKind::TimeOnly
        );
        assert_eq!(
            classify_number_format(&nf("h:mm AM/PM", Some(18))),
            NumberFormatKind::TimeOnly
        );
        assert_eq!(
            classify_number_format(&nf("[$-409]mm:ss.0", Some(164))),
            NumberFormatKind::TimeOnly
        );
        // Quoted "Date:" literal must not fool the classifier into HasDate
        assert_eq!(
            classify_number_format(&nf("\"Date:\" h:mm", Some(164))),
            NumberFormatKind::TimeOnly
        );
        // Second section after `;` is ignored
        assert_eq!(
            classify_number_format(&nf("h:mm;yyyy-mm-dd", Some(164))),
            NumberFormatKind::TimeOnly
        );
        // General with locale-only East Asian ID stays Unknown
        assert_eq!(
            classify_number_format(&nf("General", Some(27))),
            NumberFormatKind::Unknown
        );
        // General with known built-in IDs still classifies accurately
        assert_eq!(
            classify_number_format(&nf("General", Some(20))),
            NumberFormatKind::TimeOnly
        );
        assert_eq!(
            classify_number_format(&nf("General", Some(14))),
            NumberFormatKind::HasDate
        );

        // Standalone month tokens (`m`..`mmmmm`) classify as HasDate, while
        // minutes paired with `h`/`s` or AM/PM stay TimeOnly and quoted/escaped/
        // bracketed `m` stays Unknown.
        for code in ["m", "mm", "mmm", "mmmm", "mmmmm", "MMMM"] {
            assert_eq!(
                classify_number_format(&nf(code, Some(164))),
                NumberFormatKind::HasDate,
                "standalone month token {code:?} must classify as HasDate"
            );
        }
        assert_eq!(
            classify_number_format(&nf("h:mm", Some(164))),
            NumberFormatKind::TimeOnly
        );
        assert_eq!(
            classify_number_format(&nf("mm:ss", Some(164))),
            NumberFormatKind::TimeOnly
        );
        assert_eq!(
            classify_number_format(&nf("AM/PM", Some(164))),
            NumberFormatKind::TimeOnly
        );
        assert_eq!(
            classify_number_format(&nf("\"m\"", Some(164))),
            NumberFormatKind::Unknown
        );
        assert_eq!(
            classify_number_format(&nf("\\m", Some(164))),
            NumberFormatKind::Unknown
        );
        assert_eq!(
            classify_number_format(&nf("[magenta]0.00", Some(164))),
            NumberFormatKind::Unknown
        );
    }

    #[test]
    fn standalone_month_formats_in_1904_epoch_format_fractional_day_zero_as_datetime() {
        let dt = ExcelDateTime::new(0.5, ExcelDateTimeType::DateTime, true);
        for code in ["m", "mm", "mmm", "mmmm", "mmmmm"] {
            let mut nf = calamine::NumberFormat::default();
            nf.format_code = code.to_string();
            nf.format_id = Some(164);
            let mut out = String::new();
            format_excel_datetime(&dt, Some(&nf), Some(true), &mut out);
            assert_eq!(
                out, "1904-01-01 12:00:00",
                "1904 serial 0.5 with format {code:?} must preserve date"
            );
        }

        // Minutes paired with h/s still format as time-only.
        for code in ["h:mm", "mm:ss"] {
            let mut nf = calamine::NumberFormat::default();
            nf.format_code = code.to_string();
            nf.format_id = Some(164);
            let mut out = String::new();
            format_excel_datetime(&dt, Some(&nf), Some(true), &mut out);
            assert_eq!(
                out, "12:00:00",
                "1904 serial 0.5 with time-only format {code:?} must format as time"
            );
        }

        // End-to-end 1904 .xlsx with standalone month formats.
        let dir = tempfile::tempdir().unwrap();
        let xlsx = dir.path().join("months_1904.xlsx");
        let styles = r#"<?xml version="1.0" encoding="UTF-8"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <numFmts count="7">
    <numFmt numFmtId="164" formatCode="m"/>
    <numFmt numFmtId="165" formatCode="mm"/>
    <numFmt numFmtId="166" formatCode="mmm"/>
    <numFmt numFmtId="167" formatCode="mmmm"/>
    <numFmt numFmtId="168" formatCode="mmmmm"/>
    <numFmt numFmtId="169" formatCode="h:mm"/>
    <numFmt numFmtId="170" formatCode="mm:ss"/>
  </numFmts>
  <cellXfs count="8">
    <xf numFmtId="0"/>
    <xf numFmtId="164"/>
    <xf numFmtId="165"/>
    <xf numFmtId="166"/>
    <xf numFmtId="167"/>
    <xf numFmtId="168"/>
    <xf numFmtId="169"/>
    <xf numFmtId="170"/>
  </cellXfs>
</styleSheet>"#;
        let rows = r#"
<row r="1"><c r="A1" t="inlineStr"><is><t>M1</t></is></c><c r="B1" s="1"><v>0.5</v></c></row>
<row r="2"><c r="A2" t="inlineStr"><is><t>M2</t></is></c><c r="B2" s="2"><v>0.5</v></c></row>
<row r="3"><c r="A3" t="inlineStr"><is><t>M3</t></is></c><c r="B3" s="3"><v>0.5</v></c></row>
<row r="4"><c r="A4" t="inlineStr"><is><t>M4</t></is></c><c r="B4" s="4"><v>0.5</v></c></row>
<row r="5"><c r="A5" t="inlineStr"><is><t>M5</t></is></c><c r="B5" s="5"><v>0.5</v></c></row>
<row r="6"><c r="A6" t="inlineStr"><is><t>HM</t></is></c><c r="B6" s="6"><v>0.5</v></c></row>
<row r="7"><c r="A7" t="inlineStr"><is><t>MS</t></is></c><c r="B7" s="7"><v>0.5</v></c></row>"#;
        write_styled_xlsx(&xlsx, true, styles, rows);
        let text = extract_xlsx_text(&xlsx).expect("extract 1904 month formats xlsx");
        for label in ["M1", "M2", "M3", "M4", "M5"] {
            assert!(
                text.contains(&format!("{label}\t1904-01-01 12:00:00\n")),
                "missing 1904 datetime for {label}; got:\n{text}"
            );
        }
        assert!(text.contains("HM\t12:00:00\n"), "got:\n{text}");
        assert!(text.contains("MS\t12:00:00"), "got:\n{text}");
    }

    #[test]
    fn sub_millisecond_rollover_at_max_date_degrades_gracefully() {
        // 1900 epoch: 9999-12-31 23:59:59.9999+ must degrade to raw serial rather
        // than silently jumping backward 24h to "9999-12-31".
        let rollover_1900 = 2_958_465.999999999_f64;
        assert_eq!(
            fmt_dt(rollover_1900, ExcelDateTimeType::DateTime, false),
            format!("{rollover_1900}")
        );
        assert_eq!(
            fmt_cell(&DataRef::DateTime(ExcelDateTime::new(
                rollover_1900,
                ExcelDateTimeType::DateTime,
                false
            ))),
            format!("{rollover_1900}")
        );
        // Valid 9999-12-31 timestamps before sub-millisecond rollover stay formatted.
        assert_eq!(
            fmt_dt(
                2_958_465.0 + 86_399.0 / 86_400.0,
                ExcelDateTimeType::DateTime,
                false
            ),
            "9999-12-31 23:59:59"
        );
        // Valid rollover from 9999-12-30 23:59:59.9999+ -> 9999-12-31 00:00:00.
        assert_eq!(
            fmt_dt(2_958_464.999999999, ExcelDateTimeType::DateTime, false),
            "9999-12-31"
        );

        // 1904 epoch: 9999-12-31 23:59:59.9999+ must also degrade to raw serial.
        let rollover_1904 = 2_957_003.999999999_f64;
        assert_eq!(
            fmt_dt(rollover_1904, ExcelDateTimeType::DateTime, true),
            format!("{rollover_1904}")
        );
        assert_eq!(
            fmt_cell(&DataRef::DateTime(ExcelDateTime::new(
                rollover_1904,
                ExcelDateTimeType::DateTime,
                true
            ))),
            format!("{rollover_1904}")
        );
        assert_eq!(
            fmt_dt(
                2_957_003.0 + 86_399.0 / 86_400.0,
                ExcelDateTimeType::DateTime,
                true
            ),
            "9999-12-31 23:59:59"
        );
        assert_eq!(
            fmt_dt(2_957_002.999999999, ExcelDateTimeType::DateTime, true),
            "9999-12-31"
        );
    }
}
