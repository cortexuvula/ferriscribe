//! Document OCR pipeline: extract text from files (text, images, PDFs).
//!
//! Text files are read directly. Images are sent to a vision model (multi-page
//! TIFF faxes are decoded frame-by-frame into PNGs). PDFs are inspected
//! per-page via `pdf-extract`: text-rich digital pages keep their fast native
//! text without loading pdfium, while sparse/scanned pages (e.g. blank scans,
//! 1-line fax headers, or EHR watermarks) are rendered to page images by the
//! bundled pdfium library and OCR'd through the vision model in page order. No
//! external tools or installs are required — pdfium ships inside the app as a
//! Tauri resource.
//!
//! **HIPAA note:** Extracted content is never logged — only filenames and
//! page/character counts appear in tracing. Rendered page images live only in
//! RAM (never written to disk).

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

pub mod clean;
mod tiff_pages;

pub use clean::clean_ocr_text;

use medical_core::traits::ai_provider::AiProvider;
use medical_core::types::ai::{
    CompletionRequest, ContentPart, ImageUrlData, Message, MessageContent,
    REASONING_EFFORT_DISABLE, Role,
};
use pdfium_render::prelude::{PdfRenderConfig, Pdfium};

/// Result of extracting text from one file.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct OcrPageResult {
    pub filename: String,
    pub text: String,
    pub page_count: usize,
}

/// Error from the OCR pipeline.
#[derive(Debug, thiserror::Error)]
pub enum OcrError {
    #[error("file not found: {0}")]
    FileNotFound(String),
    #[error("unsupported file type: {0}")]
    UnsupportedType(String),
    #[error("failed to read file: {0}")]
    ReadError(String),
    #[error("PDF text extraction failed: {0}")]
    PdfExtraction(String),
    #[error("DOCX extraction failed: {0}")]
    DocxExtraction(String),
    #[error("XLSX extraction failed: {0}")]
    XlsxExtraction(String),
    #[error("OCR model error: {0}")]
    ModelError(String),
    #[error("file too large for OCR: {0} bytes (limit: {1} bytes)")]
    FileTooLarge(u64, u64),
}

/// Supported file extensions for OCR.
const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "bmp", "webp", "tiff", "tif"];
const TEXT_EXTENSIONS: &[&str] = &["txt", "md", "csv"];
const PDF_EXTENSIONS: &[&str] = &["pdf"];
const OFFICE_EXTENSIONS: &[&str] = &["docx", "xlsx"];

/// Closed allowlist of safe file-type labels for OCR logs (#11 / R2-10).
/// Arbitrary or patient-derived filename suffixes (e.g. `scan.Jane-Smith`)
/// map to `"unsupported"` and never reach application logs.
fn safe_ocr_file_type_label(path: &Path) -> &'static str {
    let Some(raw) = path.extension().and_then(|e| e.to_str()) else {
        return "none";
    };
    match raw.to_ascii_lowercase().as_str() {
        "pdf" => "pdf",
        "png" => "png",
        "jpg" => "jpg",
        "jpeg" => "jpeg",
        "bmp" => "bmp",
        "webp" => "webp",
        "tif" => "tif",
        "tiff" => "tiff",
        "txt" => "txt",
        "md" => "md",
        "csv" => "csv",
        "docx" => "docx",
        "xlsx" => "xlsx",
        _ => "unsupported",
    }
}

/// Static error category for [`OcrError`] safe for tracing logs (#11 / R2-10).
fn ocr_error_category(err: &OcrError) -> &'static str {
    match err {
        OcrError::FileNotFound(_) => "file_not_found",
        OcrError::UnsupportedType(_) => "unsupported_type",
        OcrError::ReadError(_) => "read_error",
        OcrError::PdfExtraction(_) => "pdf_extraction",
        OcrError::DocxExtraction(_) => "docx_extraction",
        OcrError::XlsxExtraction(_) => "xlsx_extraction",
        OcrError::ModelError(_) => "model_error",
        OcrError::FileTooLarge(_, _) => "file_too_large",
    }
}

/// Classify a file by its extension into an OCR strategy.
fn classify(path: &Path) -> Result<OcrStrategy, OcrError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .unwrap_or_default();
    if TEXT_EXTENSIONS.contains(&ext.as_str()) {
        Ok(OcrStrategy::TextFile)
    } else if IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        Ok(OcrStrategy::Image)
    } else if PDF_EXTENSIONS.contains(&ext.as_str()) {
        Ok(OcrStrategy::Pdf)
    } else if OFFICE_EXTENSIONS.contains(&ext.as_str()) {
        // Sub-classify office docs — docx and xlsx use different extractors.
        match ext.as_str() {
            "docx" => Ok(OcrStrategy::Docx),
            "xlsx" => Ok(OcrStrategy::Xlsx),
            _ => Err(OcrError::UnsupportedType(ext)),
        }
    } else {
        Err(OcrError::UnsupportedType(ext))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum OcrStrategy {
    TextFile,
    Image,
    Pdf,
    Docx,
    Xlsx,
}

/// Read a text file directly — no model call needed.
/// Uses lossy decoding so non-UTF-8 files (Latin-1, Windows-1252, etc.)
/// still produce usable text instead of a hard error.
fn read_text_file(path: &Path) -> Result<String, OcrError> {
    let bytes = std::fs::read(path).map_err(|e| OcrError::ReadError(e.to_string()))?;
    // Try UTF-8 first, fall back to lossy decode for Latin-1/Windows-1252 etc.
    Ok(String::from_utf8(bytes).unwrap_or_else(|e| {
        let lossy = String::from_utf8_lossy(e.as_bytes()).into_owned();
        tracing::warn!("OCR: text file was not valid UTF-8, decoded lossily");
        lossy
    }))
}

/// Encode raw image bytes as a base64 data URL.
/// Normalizes the format to a valid MIME subtype (jpg → jpeg).
fn encode_image_as_data_url(data: &[u8], format: &str) -> String {
    use base64::{Engine, engine::general_purpose};
    let mime = match format.to_lowercase().as_str() {
        "jpg" | "jpeg" => "jpeg",
        "png" => "png",
        "bmp" => "bmp",
        "webp" => "webp",
        _ => "png", // safe fallback
    };
    let b64 = general_purpose::STANDARD.encode(data);
    format!("data:image/{mime};base64,{b64}")
}

/// The OCR system prompt instructing the model to extract text. The
/// "exactly once" clause is a source-level mitigation for the echo family
/// (fenced echoes, plain echoes, degenerate echo loops — all observed from
/// glm-ocr 2026-09-06/08): ask for no repetition up front, and the
/// `clean` module catches what the model does anyway.
const OCR_SYSTEM_PROMPT: &str = "Extract all text from this document image. \
    Output only the extracted text, preserving the document's structure, headings, \
    and table layout. Do not add commentary or descriptions. Output the complete \
    text exactly once — never repeat or echo any part of it.";

/// Generation cap for OCR requests. An extraction of a screenshot or a
/// single PDF page is never more than a few thousand tokens — but an
/// echo-looping model (observed: 2,421 lines from one knee report) runs
/// unbounded until the per-file timeout without a cap, burning minutes of
/// local-GPU time per capture.
const OCR_MAX_TOKENS: u32 = 4096;

/// Build a CompletionRequest for a single image OCR call.
fn build_image_ocr_request(image_data_url: &str, model: &str) -> CompletionRequest {
    CompletionRequest {
        model: model.to_string(),
        messages: vec![Message {
            role: Role::User,
            content: MessageContent::Parts(vec![
                ContentPart::Text {
                    text: "Extract all text from this document.".to_string(),
                },
                ContentPart::ImageUrl {
                    image_url: ImageUrlData {
                        url: image_data_url.to_string(),
                    },
                },
            ]),
            tool_calls: vec![],
        }],
        temperature: Some(0.0),
        max_tokens: Some(OCR_MAX_TOKENS),
        system_prompt: Some(OCR_SYSTEM_PROMPT.to_string()),
        // OCR transcription needs no chain-of-thought preamble — opting out
        // prevents reasoning VLMs from burning OCR_MAX_TOKENS or hitting the
        // 120 s per-file timeout on thinking tokens.
        reasoning_effort: Some(REASONING_EFFORT_DISABLE.to_string()),
        timeout: None,
    }
}

/// OCR a single in-memory image via the vision model.
///
/// Shared by the `Image` strategy (implicitly — same flow), the scanned-PDF
/// page loop, and the screenshot-region-OCR feature in the app shell (which
/// captures screen pixels, never a file). `format` is the MIME subtype for
/// the data URL ("png", "jpeg", …). The response runs through
/// [`clean_ocr_text`] — the model's echo artifacts (fenced echoes, plain
/// echoes, degenerate loops) are stripped at this single choke point every
/// OCR consumer shares. Returns the trimmed, cleaned text, or an
/// `OcrError` on provider failure or per-file timeout.
pub async fn ocr_image_bytes(
    image_bytes: &[u8],
    format: &str,
    ocr_model: &str,
    provider: &Arc<dyn AiProvider>,
) -> Result<String, OcrError> {
    let data_url = encode_image_as_data_url(image_bytes, format);
    let request = build_image_ocr_request(&data_url, ocr_model);
    match tokio::time::timeout(OCR_PER_FILE_TIMEOUT, provider.complete(request)).await {
        Ok(Ok(response)) => Ok(clean_ocr_text(response.content.trim())),
        Ok(Err(e)) => Err(OcrError::ModelError(e.to_string())),
        Err(_) => Err(OcrError::ModelError(
            "OCR timed out after 120 seconds".to_string(),
        )),
    }
}

/// Extract embedded text from a PDF using `pdf-extract`.
///
/// Returns the concatenated text content. For scanned PDFs (image-only),
/// this will return empty — rasterization + vision OCR is deferred to v2.
///
/// Kept as a synchronous helper for unit tests; the production path in
/// `extract_text` calls `pdf_extract::extract_text` inline inside
/// `spawn_blocking` so panics can be caught.
#[allow(dead_code)]
fn extract_pdf_text(path: &Path) -> Result<String, OcrError> {
    if !path.exists() {
        return Err(OcrError::FileNotFound(path.display().to_string()));
    }
    let text =
        pdf_extract::extract_text(path).map_err(|e| OcrError::PdfExtraction(e.to_string()))?;
    Ok(text.trim().to_string())
}

/// Maximum file size for OCR processing (100 MB). Guards against OOM when
/// reading large images or PDFs into memory and base64-encoding them.
const MAX_OCR_FILE_BYTES: u64 = 100 * 1024 * 1024;

/// Per-file timeout for vision model OCR calls. Prevents a single slow or
/// hung image from stalling the whole batch indefinitely.
const OCR_PER_FILE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Render DPI for scanned-PDF rasterization. 150 is a standard OCR DPI — high
/// enough for the vision model to read text, low enough to bound image size
/// (and thus token cost per page).
const PDF_OCR_DPI: u32 = 150;

/// Maximum number of pages to rasterize + OCR per scanned PDF or multi-page
/// TIFF. Bounds work and RAM usage for very large documents.
const MAX_PDF_OCR_PAGES: usize = 50;

/// Minimum non-whitespace characters a PDF page's embedded text layer must
/// contain to be treated as complete native digital text. Pages below this
/// threshold (empty scans, 1-line fax headers, EHR watermarks, bare page
/// numbers) are rasterized and OCR'd via pdfium.
const MIN_NATIVE_PDF_PAGE_CHARS: usize = 50;

/// Count non-whitespace characters in a page's extracted text.
fn non_whitespace_char_count(text: &str) -> usize {
    text.chars().filter(|c| !c.is_whitespace()).count()
}

/// Whether a single PDF page's native extracted text is too sparse to trust
/// as complete digital text (e.g. blank scan, 1-line fax header, EHR watermark).
fn page_needs_ocr(native_text: &str) -> bool {
    non_whitespace_char_count(native_text) < MIN_NATIVE_PDF_PAGE_CHARS
}

/// Message shown when a scanned PDF is detected but the pdfium renderer isn't
/// available (it couldn't be downloaded or loaded). The library is fetched into
/// the app data dir on first use; if that fails (offline, etc.) this message
/// tells the user how to recover.
const PDFIUM_UNAVAILABLE_MSG: &str = "[Scanned PDF detected (no text layer), but the PDF renderer (pdfium) \
     could not be downloaded or loaded. Check your internet connection and try \
     again; if it persists, check the logs.]";

/// Pinned `bblanchon/pdfium-binaries` release tag. The pdfium library is
/// downloaded from this GitHub release into the app data dir on first scanned-PDF
/// OCR (mirroring how whisper models are fetched). Pinned for reproducibility.
const PDFIUM_BIN_VERSION: &str = "chromium/7999";

/// Extract text from a .docx file by reading word/document.xml from the ZIP
/// archive and concatenating all `<w:t>` element contents.
fn extract_docx_text(path: &Path) -> Result<String, OcrError> {
    let file = std::fs::File::open(path).map_err(|e| OcrError::ReadError(e.to_string()))?;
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
            use std::io::Read;
            zf.take(10 * 1024 * 1024) // 10MB cap on XML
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

    // Parse XML and extract text from <w:t> elements.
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
                if name.as_ref() == "w:t" {
                    in_t = true;
                } else if name.as_ref() == "w:p" {
                    in_paragraph = true;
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
                // Since quick-xml 0.42, Text events carry `str` content
                // directly; `&amp;` still never appears here — entities
                // arrive as their own GeneralRef event below.
                text_parts.push(e.into_inner().into_owned());
            }
            Ok(Event::GeneralRef(e)) if in_t => {
                // quick-xml emits entity references as their own event,
                // carrying the content BETWEEN `&` and `;` ("amp", "#38");
                // `BytesRef` derefs to `&str` since 0.42.
                if let Some(text) = resolve_xml_entity(&e) {
                    text_parts.push(text);
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                tracing::warn!(error = %e, "docx XML parse error, partial extraction");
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
fn resolve_xml_entity(content: &str) -> Option<String> {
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

/// Extract cell values from an .xlsx file using calamine.
fn extract_xlsx_text(path: &Path) -> Result<String, OcrError> {
    use calamine::{Data, Reader, Xlsx, open_workbook};

    let mut workbook: Xlsx<_> =
        open_workbook(path).map_err(|e| OcrError::XlsxExtraction(format!("xlsx open: {e}")))?;

    let mut lines = Vec::new();
    for sheet_name in workbook.sheet_names().clone() {
        lines.push(format!("--- Sheet: {} ---", sheet_name));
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
                lines.push(cells.join("\t"));
            }
        }
        lines.push(String::new()); // blank line between sheets
    }

    Ok(lines.join("\n").trim().to_string())
}

// ---------------------------------------------------------------------------
// Scanned-PDF rasterization (pdfium, runtime-fetched)
// ---------------------------------------------------------------------------

/// Map the compile target to a `(archive_asset, archive_member, lib_filename)`
/// triple for the bblanchon/pdfium-binaries release. `lib_filename` is the
/// platform-default name that `Pdfium::pdfium_platform_library_name_at_path`
/// looks for at bind time.
fn pdfium_target() -> (&'static str, &'static str, &'static str) {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        (
            "pdfium-mac-arm64.tgz",
            "lib/libpdfium.dylib",
            "libpdfium.dylib",
        )
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        (
            "pdfium-mac-x64.tgz",
            "lib/libpdfium.dylib",
            "libpdfium.dylib",
        )
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        ("pdfium-linux-x64.tgz", "lib/libpdfium.so", "libpdfium.so")
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        ("pdfium-win-x64.tgz", "bin/pdfium.dll", "pdfium.dll")
    }
}

/// Pinned SHA-256 digests of the `bblanchon/pdfium-binaries` release assets
/// (`.tgz` archives) for [`PDFIUM_BIN_VERSION`]. The pdfium library is dlopen'd
/// — a compromised mirror or MITM on this download would execute arbitrary code
/// — so the archive digest is mandatory, exactly like the whisper-server binary
/// in `medical-sharing`. Regenerate when bumping `PDFIUM_BIN_VERSION`:
/// `curl -sL <release-url>/<asset>.tgz | shasum -a 256`.
const PDFIUM_SHA256: &[(&str, &str)] = &[
    (
        "pdfium-mac-arm64.tgz",
        "e214ee33f22b2204daa765a545aee1e425d88448e6154dac95c6a06206b7437f",
    ),
    (
        "pdfium-mac-x64.tgz",
        "4b924d948d2ec4863435d375a94541b4003c59f8adc28cc5e4236b0ab81a355d",
    ),
    (
        "pdfium-linux-x64.tgz",
        "c3af580f9df0fef9545b44115bc5ea440f286956b5f231df69fb373b8efc4f69",
    ),
    (
        "pdfium-win-x64.tgz",
        "55329d5cb5de8a379a2fc563106492d7f385a1f795d18970922c71f708f9fbb4",
    ),
];

/// Optional compiled-in SHA-256 digests of the extracted (final on-disk)
/// pdfium library for [`PDFIUM_BIN_VERSION`].
///
/// Compiled-in vs recorded-at-extraction provenance:
/// - **Compiled-in**: [`PDFIUM_SHA256`] pins the `.tgz` release archive digest
///   for every supported target and is enforced by `download_bytes` before
///   extraction. Where a target's extracted binary bytes are deterministic
///   across hosts, its library SHA-256 may additionally be pinned here.
/// - **Recorded-at-extraction**: on macOS, `ad_hoc_sign` re-signs
///   `libpdfium.dylib` in place (`codesign --force --options runtime --sign -`)
///   so the on-disk Mach-O bytes differ from the raw tarball member. Right
///   after verified extraction (and optional ad-hoc signing), we compute the
///   final library's `(size, sha256)` and atomically write a `0600`
///   `.integrity.json` receipt bound to `PDFIUM_BIN_VERSION` and the
///   compiled-in archive SHA-256. Every load re-verifies non-symlink status,
///   exact byte size, and full SHA-256 via `medical_core::net::verified_file`
///   before `dlopen`. (The strategic fix for same-UID tampering on macOS is
///   bundling a notarized `libpdfium` and removing `disable-library-validation`.)
const PDFIUM_LIB_SHA256: &[(&str, &str)] = &[];

const PDFIUM_VERSION_FILE: &str = ".version";
const PDFIUM_INTEGRITY_FILE: &str = ".integrity.json";
const MAX_PDFIUM_RECEIPT_BYTES: u64 = 16 * 1024;
/// Upper bound on an extracted pdfium shared library (guards against gzip/tar bombs).
const MAX_PDFIUM_LIB_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct PdfiumIntegrityReceipt {
    version: String,
    asset: String,
    archive_sha256: String,
    lib_name: String,
    size: u64,
    sha256: String,
}

/// The pinned archive digest for `asset`, if this build's platform asset has one.
/// `ensure_pdfium_available` refuses to download without it.
fn pdfium_sha256(asset: &str) -> Option<&'static str> {
    PDFIUM_SHA256
        .iter()
        .find(|(name, _)| *name == asset)
        .map(|(_, hash)| *hash)
}

/// Optional compiled-in extracted-library digest for `asset`.
fn pdfium_lib_sha256(asset: &str) -> Option<&'static str> {
    PDFIUM_LIB_SHA256
        .iter()
        .find(|(name, _)| *name == asset)
        .map(|(_, hash)| *hash)
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Ensure `dir` exists as a real (non-symlink) directory with `0700`
/// permissions on Unix. Refuses symlinked or non-directory targets.
fn ensure_private_pdfium_dir(dir: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "refusing symlinked pdfium cache directory",
                ));
            }
            if !meta.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "expected pdfium cache directory, found non-directory",
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true).mode(0o700);
                builder.create(dir)?;
            }
            #[cfg(not(unix))]
            {
                std::fs::create_dir_all(dir)?;
            }
        }
        Err(e) => return Err(e),
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::symlink_metadata(dir)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing symlinked or non-directory pdfium cache",
            ));
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }

    Ok(())
}

/// Read a small regular (non-symlink) file bounded to `max_bytes`.
fn read_regular_file_bounded(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing symlink or non-regular file",
        ));
    }
    if meta.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "metadata file exceeds size bound",
        ));
    }
    let file = std::fs::File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing non-regular file",
        ));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    let mut limited = file.take(max_bytes + 1);
    limited.read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "metadata file exceeded size bound while reading",
        ));
    }
    Ok(buf)
}

/// Atomically write a private (`0600` on Unix) file inside `dir`, refusing
/// symlinks at `dir` or at the destination file.
fn write_private_file_atomic(dir: &Path, file_name: &str, content: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    let dir_meta = std::fs::symlink_metadata(dir)?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing symlinked or non-directory parent",
        ));
    }

    let dest = dir.join(file_name);
    if let Ok(meta) = std::fs::symlink_metadata(&dest)
        && (meta.file_type().is_symlink() || !meta.file_type().is_file())
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to replace symlink or non-regular file",
        ));
    }

    let tmp_path = dir.join(format!(".tmp-{}", uuid::Uuid::new_v4().simple()));
    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(content)?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }

    if let Ok(meta) = std::fs::symlink_metadata(&dest)
        && meta.file_type().is_symlink()
    {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "destination became symlink before rename",
        ));
    }

    if let Err(e) = std::fs::rename(&tmp_path, &dest) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
}

/// Remove a staging directory on drop unless already cleaned up.
struct RemoveDirOnDrop(std::path::PathBuf);
impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Verify a cached pdfium directory before reuse or `dlopen`:
/// - `pdfium_dir` must be a real (non-symlink) directory.
/// - `.version` must be a regular non-symlink file matching [`PDFIUM_BIN_VERSION`].
/// - `.integrity.json` must be a regular non-symlink file bound to
///   [`PDFIUM_BIN_VERSION`] and the compiled-in [`PDFIUM_SHA256`] archive digest
///   (and [`PDFIUM_LIB_SHA256`] when populated).
/// - The platform library must be a regular non-symlink file passing full
///   size + SHA-256 verification via [`medical_core::net::verified_file`].
fn verify_pdfium_dir(pdfium_dir: &Path) -> Result<std::path::PathBuf, String> {
    let dir_meta = std::fs::symlink_metadata(pdfium_dir)
        .map_err(|e| format!("pdfium cache dir unavailable: {e}"))?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err("refusing symlinked or non-directory pdfium cache".into());
    }

    let (asset, _member, lib_name) = pdfium_target();
    let expected_archive_sha256 = pdfium_sha256(asset).ok_or_else(|| {
        format!("no pinned archive SHA-256 for pdfium asset {asset} at {PDFIUM_BIN_VERSION}")
    })?;

    let version_bytes = read_regular_file_bounded(&pdfium_dir.join(PDFIUM_VERSION_FILE), 256)
        .map_err(|e| format!("pdfium version stamp invalid: {e}"))?;
    let version = std::str::from_utf8(&version_bytes)
        .map_err(|_| "pdfium version stamp is not UTF-8".to_string())?;
    if version.trim() != PDFIUM_BIN_VERSION {
        return Err("pdfium version stamp mismatch".into());
    }

    let receipt_bytes = read_regular_file_bounded(
        &pdfium_dir.join(PDFIUM_INTEGRITY_FILE),
        MAX_PDFIUM_RECEIPT_BYTES,
    )
    .map_err(|e| format!("pdfium integrity receipt missing or invalid: {e}"))?;
    let receipt: PdfiumIntegrityReceipt = serde_json::from_slice(&receipt_bytes)
        .map_err(|e| format!("pdfium integrity receipt malformed: {e}"))?;

    if receipt.version != PDFIUM_BIN_VERSION
        || receipt.asset != asset
        || receipt.archive_sha256 != expected_archive_sha256
        || receipt.lib_name != lib_name
        || receipt.size == 0
        || !is_valid_sha256_hex(&receipt.sha256)
    {
        return Err("pdfium integrity receipt failed metadata validation".into());
    }
    if let Some(pinned_lib_sha) = pdfium_lib_sha256(asset)
        && receipt.sha256 != pinned_lib_sha
    {
        return Err("pdfium integrity receipt does not match compiled library SHA-256".into());
    }

    let lib_path = pdfium_dir.join(lib_name);
    let lib_meta = std::fs::symlink_metadata(&lib_path)
        .map_err(|e| format!("pdfium library unavailable: {e}"))?;
    if lib_meta.file_type().is_symlink() || !lib_meta.file_type().is_file() {
        return Err("refusing symlinked or non-regular pdfium library".into());
    }
    if !medical_core::net::verified_file(&lib_path, receipt.size, &receipt.sha256) {
        return Err("pdfium library failed SHA-256 integrity verification".into());
    }

    Ok(lib_path)
}

/// Extract `member` from verified in-memory `.tgz` bytes into a private
/// staging subdir, optionally ad-hoc sign on macOS, atomically install into
/// `pdfium_dir`, and record the verified `.integrity.json` + `.version` stamps.
fn install_pdfium_from_tgz_bytes(
    pdfium_dir: &Path,
    tgz_bytes: &[u8],
    asset: &str,
    member: &str,
    lib_name: &str,
    archive_sha256: &str,
    run_codesign: bool,
) -> Result<std::path::PathBuf, String> {
    ensure_private_pdfium_dir(pdfium_dir).map_err(|e| format!("create pdfium dir: {e}"))?;

    let staging_dir = pdfium_dir.join(format!(".staging-{}", uuid::Uuid::new_v4().simple()));
    {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&staging_dir)
                .map_err(|e| format!("create pdfium staging dir: {e}"))?;
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir(&staging_dir)
                .map_err(|e| format!("create pdfium staging dir: {e}"))?;
        }
    }
    let _staging_guard = RemoveDirOnDrop(staging_dir.clone());

    let staged_lib = staging_dir.join(lib_name);
    extract_member_from_bytes(tgz_bytes, member, &staged_lib)
        .map_err(|e| format!("extract {member}: {e}"))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staged_lib, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("chmod pdfium lib: {e}"))?;
    }

    // macOS: ad-hoc sign with Hardened Runtime so the dylib loads under the
    // notarized app's Hardened Runtime. No Developer ID needed — the dylib is
    // NOT part of the app bundle (it's in the writable data dir), so it is
    // outside notarization scope; ad-hoc signing suffices for loading. The
    // app's disable-library-validation entitlement permits loading a dylib
    // not signed with its Team ID. Note: no `--timestamp` — secure timestamps
    // contact Apple's server and add nothing to an ad-hoc signature.
    #[cfg(target_os = "macos")]
    if run_codesign {
        ad_hoc_sign(&staged_lib)?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staged_lib, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("re-chmod signed pdfium lib: {e}"))?;
    }
    #[cfg(not(target_os = "macos"))]
    let _ = run_codesign;

    let staged_meta = std::fs::symlink_metadata(&staged_lib)
        .map_err(|e| format!("stat staged pdfium lib: {e}"))?;
    if !staged_meta.file_type().is_file() || staged_meta.len() == 0 {
        return Err("extracted pdfium library is empty or non-regular".into());
    }
    let size = staged_meta.len();
    let sha256 = medical_core::net::file_sha256(&staged_lib)
        .map_err(|e| format!("hash staged pdfium lib: {e}"))?;

    if let Some(pinned_lib_sha) = pdfium_lib_sha256(asset)
        && sha256 != pinned_lib_sha
    {
        return Err("extracted pdfium library SHA-256 does not match compiled pin".into());
    }

    let lib_path = pdfium_dir.join(lib_name);
    let version_path = pdfium_dir.join(PDFIUM_VERSION_FILE);
    let receipt_path = pdfium_dir.join(PDFIUM_INTEGRITY_FILE);

    // Clear any stale, tampered, or symlinked cache files before publishing
    // (remove_file unlinks symlinks without following them).
    let _ = std::fs::remove_file(&version_path);
    let _ = std::fs::remove_file(&receipt_path);
    let _ = std::fs::remove_file(&lib_path);

    std::fs::rename(&staged_lib, &lib_path).map_err(|e| format!("install pdfium lib: {e}"))?;

    let receipt = PdfiumIntegrityReceipt {
        version: PDFIUM_BIN_VERSION.to_string(),
        asset: asset.to_string(),
        archive_sha256: archive_sha256.to_string(),
        lib_name: lib_name.to_string(),
        size,
        sha256,
    };
    let receipt_bytes = serde_json::to_vec(&receipt)
        .map_err(|e| format!("serialize pdfium integrity receipt: {e}"))?;
    write_private_file_atomic(pdfium_dir, PDFIUM_INTEGRITY_FILE, &receipt_bytes)
        .map_err(|e| format!("write pdfium integrity receipt: {e}"))?;
    write_private_file_atomic(
        pdfium_dir,
        PDFIUM_VERSION_FILE,
        PDFIUM_BIN_VERSION.as_bytes(),
    )
    .map_err(|e| format!("stamp version: {e}"))?;

    verify_pdfium_dir(pdfium_dir)?;
    Ok(pdfium_dir.to_path_buf())
}

/// Serializes the pdfium download/extract/bind path. Without it, two
/// concurrent OCR batches both seeing an empty cache would race the
/// `.part` file writes, the archive rename (which outright fails on
/// Windows when the destination exists), and the lib extraction —
/// producing a torn archive or a library bound mid-rewrite.
static PDFIUM_ENSURE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Verify a cached pdfium directory on a blocking thread, refusing symlinks
/// and tightening directory permissions to `0700` on Unix. Returns
/// `Ok(Some((pdfium_dir, verified_lib_path)))` on cache hit, `Ok(None)` on
/// miss, or `Err` if the cache path is a symlink / non-directory.
fn check_cached_pdfium_verified_blocking(
    data_dir: &Path,
    prepare_dir_on_miss: bool,
) -> Result<Option<(std::path::PathBuf, std::path::PathBuf)>, String> {
    let pdfium_dir = data_dir.join("pdfium");
    if let Ok(meta) = std::fs::symlink_metadata(&pdfium_dir)
        && (meta.file_type().is_symlink() || !meta.is_dir())
    {
        return Err("refusing symlinked or non-directory pdfium cache".into());
    }

    if let Ok(verified_lib_path) = verify_pdfium_dir(&pdfium_dir) {
        ensure_private_pdfium_dir(&pdfium_dir).map_err(|e| format!("tighten pdfium dir: {e}"))?;
        return Ok(Some((pdfium_dir, verified_lib_path)));
    }

    if prepare_dir_on_miss {
        // Create/verify the private 0700 cache dir before hitting the network so
        // a symlinked cache dir fails closed without downloading anything.
        ensure_private_pdfium_dir(&pdfium_dir).map_err(|e| format!("create pdfium dir: {e}"))?;
    }
    Ok(None)
}

/// Internal helper shared by [`ensure_pdfium_available`] and
/// [`ensure_pdfium_initialized`]. Runs all cache-verification filesystem work
/// (including the ~25 MB SHA-256 check) on `tokio::task::spawn_blocking` and
/// returns `(pdfium_dir, verified_lib_path)` so [`ensure_pdfium_initialized`]
/// does not hash the library a second time before `dlopen` (#85.8).
async fn ensure_pdfium_available_verified(
    data_dir: &Path,
) -> Result<(std::path::PathBuf, std::path::PathBuf), String> {
    // Fast path before taking the lock (uncontended once cached and verified).
    let data_dir_fast = data_dir.to_path_buf();
    if let Some(hit) = tokio::task::spawn_blocking(move || {
        check_cached_pdfium_verified_blocking(&data_dir_fast, false)
    })
    .await
    .map_err(|e| format!("pdfium cache check task failed: {e}"))??
    {
        return Ok(hit);
    }

    let _guard = PDFIUM_ENSURE_LOCK.lock().await;
    // Re-check after acquiring: another task may have completed the download
    // while we waited, and ensure the private 0700 cache dir exists before
    // touching the network.
    let data_dir_locked = data_dir.to_path_buf();
    if let Some(hit) = tokio::task::spawn_blocking(move || {
        check_cached_pdfium_verified_blocking(&data_dir_locked, true)
    })
    .await
    .map_err(|e| format!("pdfium cache check task failed: {e}"))??
    {
        return Ok(hit);
    }

    let (asset, member, lib_name) = pdfium_target();

    // The library is dlopen'd, so an unverified download means arbitrary code
    // execution from a compromised mirror — refuse to fetch without the
    // pinned digest for this platform's asset.
    let expected = pdfium_sha256(asset).ok_or_else(|| {
        format!("no pinned SHA-256 for pdfium asset {asset} at {PDFIUM_BIN_VERSION}; refusing unverified download")
    })?;
    let url = format!(
        "https://github.com/bblanchon/pdfium-binaries/releases/download/{PDFIUM_BIN_VERSION}/{asset}"
    );
    tracing::info!(%url, "downloading pdfium for scanned-PDF OCR");
    let bytes = medical_core::net::download_bytes(&url, Some(expected))
        .await
        .map_err(|e| format!("download pdfium: {e}"))?;

    // Extract just the library member into a private staging subdir, then
    // (on macOS) ad-hoc sign, hash, and publish atomically. Archive
    // decompression, codesign, and SHA-256 hashing are synchronous CPU/disk
    // work — keep them off the tokio worker.
    let pdfium_dir = data_dir.join("pdfium");
    let (bin_dir, verified_lib_path) = tokio::task::spawn_blocking(
        move || -> Result<(std::path::PathBuf, std::path::PathBuf), String> {
            let dir = install_pdfium_from_tgz_bytes(
                &pdfium_dir,
                &bytes,
                asset,
                member,
                lib_name,
                expected,
                true,
            )?;
            let lib_path = dir.join(lib_name);
            Ok((dir, lib_path))
        },
    )
    .await
    .map_err(|e| format!("pdfium extract task failed: {e}"))??;
    tracing::info!(path = %bin_dir.display(), "pdfium ready");
    Ok((bin_dir, verified_lib_path))
}

/// Ensure the pdfium library is present and integrity-verified in
/// `{data_dir}/pdfium/` (`0700` on Unix), downloading + extracting it (and
/// ad-hoc signing on macOS) if missing, stale, or tampered. Returns the
/// directory containing the verified lib. Fails closed immediately if the
/// cache directory itself is a symlink.
pub async fn ensure_pdfium_available(data_dir: &Path) -> Result<std::path::PathBuf, String> {
    let (dir, _) = ensure_pdfium_available_verified(data_dir).await?;
    Ok(dir)
}

/// The pdfium dir, if the cache directory, stamps, and library all pass
/// non-symlink + SHA-256 integrity verification for [`PDFIUM_BIN_VERSION`].
#[cfg(test)]
fn cached_pdfium_dir(data_dir: &Path) -> Option<std::path::PathBuf> {
    let pdfium_dir = data_dir.join("pdfium");
    verify_pdfium_dir(&pdfium_dir).ok().map(|_| pdfium_dir)
}

/// Idempotently ensure pdfium is downloaded (if needed), verified, and bound.
/// Safe to call repeatedly; a no-op once bound. Callers (the OCR command)
/// should invoke this before [`extract_text`] when the batch contains PDFs.
pub async fn ensure_pdfium_initialized(data_dir: &Path) -> Result<(), String> {
    if PDFIUM.get().is_some() {
        return Ok(());
    }
    let (lib_dir, verified_lib_path) = ensure_pdfium_available_verified(data_dir).await?;
    tokio::task::spawn_blocking(move || {
        if let Err(e) = bind_verified_pdfium(&lib_dir, &verified_lib_path) {
            // A cached lib that fails to bind would otherwise fail forever.
            // Clear the stamps so the next call re-fetches a fresh copy.
            let _ = std::fs::remove_file(lib_dir.join(PDFIUM_VERSION_FILE));
            let _ = std::fs::remove_file(lib_dir.join(PDFIUM_INTEGRITY_FILE));
            Err(e)
        } else {
            Ok(())
        }
    })
    .await
    .map_err(|e| format!("pdfium init task failed: {e}"))?
}

/// Extract a single `member` from in-memory `.tgz` bytes to a new file `dest`.
fn extract_member_from_bytes(tgz_bytes: &[u8], member: &str, dest: &Path) -> std::io::Result<()> {
    use flate2::read::GzDecoder;
    use std::io::Read;

    let gz = GzDecoder::new(std::io::Cursor::new(tgz_bytes));
    let mut archive = tar::Archive::new(gz);
    for entry in archive.entries()? {
        let entry = entry?;
        if entry.path()?.to_str() == Some(member) {
            if !entry.header().entry_type().is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("archive member {member} is not a regular file"),
                ));
            }
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o700);
            }
            let mut dest_file = opts.open(dest)?;
            let mut limited = entry.take(MAX_PDFIUM_LIB_BYTES + 1);
            let copied = std::io::copy(&mut limited, &mut dest_file)?;
            if copied > MAX_PDFIUM_LIB_BYTES {
                drop(dest_file);
                let _ = std::fs::remove_file(dest);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("archive member {member} exceeds extraction size cap"),
                ));
            }
            dest_file.sync_all()?;
            return Ok(());
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!("member {member} not found in archive"),
    ))
}

/// macOS: strip extended attributes and ad-hoc sign the dylib with Hardened
/// Runtime, so it loads under the app's Hardened Runtime. No `--timestamp` —
/// secure timestamps contact Apple's server and add nothing to an ad-hoc
/// signature (the dylib lives outside the bundle, so it never notarizes).
#[cfg(target_os = "macos")]
fn ad_hoc_sign(lib: &Path) -> Result<(), String> {
    // Strip xattrs (prevents "resource fork / detritus" rejection).
    let _ = std::process::Command::new("xattr")
        .args(["-cr"])
        .arg(lib)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    let status = std::process::Command::new("codesign")
        .args(["--force", "--options", "runtime", "--sign", "-"])
        .arg(lib)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|e| format!("run codesign: {e}"))?;
    if !status.success() {
        return Err(format!("codesign ad-hoc failed (exit {:?})", status.code()));
    }
    Ok(())
}

/// The pdfium renderer, bound once via [`ensure_pdfium_initialized`] /
/// [`init_pdfium`]. Guarded by a `Mutex` because pdfium is not safe for
/// concurrent calls from multiple threads (the safe wrapper's bindings are
/// `Send` but not `Sync`). All rendering for a given PDF happens inside a
/// single `spawn_blocking` closure, so the lock is held briefly and serially.
static PDFIUM: OnceLock<Mutex<Pdfium>> = OnceLock::new();

/// Bind pdfium after [`verify_pdfium_dir`] has already succeeded for `lib_dir`.
fn bind_verified_pdfium(lib_dir: &Path, verified_lib_path: &Path) -> Result<(), String> {
    if PDFIUM.get().is_some() {
        return Ok(());
    }
    let lib_path = Pdfium::pdfium_platform_library_name_at_path(lib_dir);
    if lib_path != verified_lib_path {
        return Err("pdfium library path mismatch against verified binary".into());
    }
    let bindings = Pdfium::bind_to_library(lib_path)
        .map_err(|e| format!("pdfium bind_to_library({:?}): {e}", lib_dir))?;
    let _ = PDFIUM.set(Mutex::new(Pdfium::new(bindings)));
    Ok(())
}

/// Bind pdfium from a directory containing the verified platform library.
/// Idempotent. Enforces non-symlink + SHA-256 verification before `dlopen`.
/// Usually called by [`ensure_pdfium_initialized`]; exposed for tests that want
/// to bind against a pre-placed lib.
pub fn init_pdfium(lib_dir: &Path) -> Result<(), String> {
    if PDFIUM.get().is_some() {
        return Ok(());
    }
    let verified_lib_path = verify_pdfium_dir(lib_dir)?;
    bind_verified_pdfium(lib_dir, &verified_lib_path)
}

/// Render selected (or all, up to `max_pages`) pages of `pdf_path` to in-memory
/// PNG bytes at [`PDF_OCR_DPI`], via the bundled pdfium.
///
/// When `target_pages` is `Some(pages)`, only those 1-based page numbers are
/// loaded and rendered (skipping text-rich native pages in hybrid PDFs), capped
/// at `max_pages`. When `None`, pages `1..=min(total_pages, max_pages)` are
/// rendered. PHI never touches disk — rendered pages live only in RAM.
/// Synchronous (CPU + FFI work); callers should run it on a `spawn_blocking`
/// thread. Returns `Err(PDFIUM_UNAVAILABLE_MSG.to_string())` if pdfium wasn't
/// initialized, or `Err(<reason>)` on load/render failure.
struct RenderedPdfPages {
    pages: Vec<(usize, Vec<u8>)>,
    total_pages: usize,
}

fn render_pdf_pages_selected(
    pdf_path: &Path,
    target_pages: Option<&[usize]>,
    max_pages: usize,
) -> Result<RenderedPdfPages, String> {
    use std::io::Cursor;

    let pdfium = PDFIUM
        .get()
        .ok_or_else(|| PDFIUM_UNAVAILABLE_MSG.to_string())?;
    let pdfium = pdfium
        .lock()
        .map_err(|e| format!("pdfium mutex poisoned: {e}"))?;

    let document = pdfium
        .load_pdf_from_file(pdf_path, None)
        .map_err(|e| format!("pdfium load_pdf: {e}"))?;

    let total_pages = document.pages().len() as usize;
    // PDF user-space units are 1/72 inch; scale to the target DPI.
    let scale = PDF_OCR_DPI as f32 / 72.0;
    let page_numbers: Vec<usize> = match target_pages {
        Some(requested) => requested
            .iter()
            .copied()
            .filter(|&p| p >= 1 && p <= total_pages)
            .take(max_pages)
            .collect(),
        None => (1..=total_pages.min(max_pages)).collect(),
    };

    let mut pages: Vec<(usize, Vec<u8>)> = Vec::with_capacity(page_numbers.len());
    for page_num in page_numbers {
        let Ok(page_idx) = i32::try_from(page_num - 1) else {
            break;
        };
        let page = document
            .pages()
            .get(page_idx)
            .map_err(|e| format!("pdfium load page {page_num}: {e}"))?;
        // Render at a pixel width matching PDF_OCR_DPI for this page's width.
        let target_w = ((page.width().value * scale).round() as i32).max(1);
        let config = PdfRenderConfig::new().set_target_width(target_w);
        let img = page
            .render_with_config(&config)
            .map_err(|e| format!("pdfium render page {page_num}: {e}"))?
            .as_image()
            .map_err(|e| format!("pdfium as_image page {page_num}: {e}"))?;
        let mut png = Vec::new();
        img.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .map_err(|e| format!("png encode page {page_num}: {e}"))?;
        pages.push((page_num, png));
    }
    Ok(RenderedPdfPages { pages, total_pages })
}

#[cfg(test)]
fn render_pdf_pages(pdf_path: &Path) -> Result<RenderedPdfPages, String> {
    render_pdf_pages_selected(pdf_path, None, MAX_PDF_OCR_PAGES)
}

/// Extract native text per page across the PDF's real page count (#87.3).
///
/// Unlike `pdf_extract::extract_text_by_pages` (which stops silently at the
/// first page `k` that hits a font/CMap/stream error, dropping pages `k..=N`),
/// this loads the document once via `pdf_extract::Document::load`, obtains the
/// true page count from `doc.get_pages().len()`, and extracts every page
/// `1..=N` individually with per-page error and panic isolation. Any page that
/// fails native extraction yields `""` so it is classified as sparse and routed
/// to pdfium OCR instead of silently dropped.
fn extract_native_pdf_pages(
    path: &Path,
    file_ext: &'static str,
) -> Result<Vec<String>, pdf_extract::OutputError> {
    let mut doc = pdf_extract::Document::load(path)?;
    if doc.is_encrypted() {
        doc.decrypt("")?;
    }

    let real_total_pages = doc.get_pages().len();
    if real_total_pages == 0 {
        return Ok(Vec::new());
    }

    let mut pages = Vec::with_capacity(real_total_pages);
    let mut failed_pages = 0usize;
    for page_num in 1..=(real_total_pages as u32) {
        let mut page_text = String::new();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut output = pdf_extract::PlainTextOutput::new(&mut page_text);
            pdf_extract::output_doc_page(&doc, &mut output, page_num)
        }));
        match outcome {
            Ok(Ok(())) => pages.push(page_text.trim().to_string()),
            Ok(Err(_)) | Err(_) => {
                failed_pages += 1;
                pages.push(String::new());
            }
        }
    }

    if failed_pages > 0 {
        tracing::warn!(
            file_ext = %file_ext,
            total_pages = real_total_pages,
            failed_pages,
            "OCR: native PDF text extraction failed on some pages; routing them to pdfium OCR"
        );
    }

    Ok(pages)
}

/// Process a single PDF file using per-page text extraction + selective pdfium
/// rasterization for sparse/scanned pages.
///
/// - Completely text-rich digital PDFs (every page >= [`MIN_NATIVE_PDF_PAGE_CHARS`]
///   non-whitespace chars) return immediately without invoking `render_pages` or
///   the vision provider.
/// - Hybrid and fax-stamped PDFs keep fast native text for rich pages and OCR
///   only sparse pages (capped at `max_ocr_pages`), preserving exact page order
///   and appending a truncation notice if scanned pages exceed the cap.
/// - Purely scanned PDFs (no native text on any page) OCR all pages up to
///   `max_ocr_pages` and surface `PDFIUM_UNAVAILABLE_MSG` if pdfium cannot run.
async fn process_pdf_file<F>(
    path: &Path,
    filename: String,
    file_ext: &'static str,
    ocr_model: &str,
    provider: &Arc<dyn AiProvider>,
    max_ocr_pages: usize,
    render_pages: F,
) -> OcrPageResult
where
    F: FnOnce(&Path, Option<&[usize]>, usize) -> Result<RenderedPdfPages, String> + Send + 'static,
{
    let path_buf = path.to_path_buf();
    let extracted = tokio::task::spawn_blocking(move || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            extract_native_pdf_pages(&path_buf, file_ext)
        }))
    })
    .await;

    let native_pages: Vec<String> = match extracted {
        Ok(Ok(Ok(pages))) => pages,
        Ok(Ok(Err(e))) => {
            let err_str = e.to_string();
            let msg = if err_str.to_lowercase().contains("password")
                || err_str.to_lowercase().contains("encrypt")
            {
                "[This PDF is password-protected. Remove the password and retry.]".to_string()
            } else {
                format!("[PDF could not be parsed: {err_str}]")
            };
            tracing::warn!(file_ext = %file_ext, error = %err_str, "OCR: PDF extraction failed");
            return OcrPageResult {
                filename,
                text: msg,
                page_count: 0,
            };
        }
        Ok(Err(_)) => {
            tracing::warn!(file_ext = %file_ext, "OCR: PDF parser panicked (corrupt file)");
            return OcrPageResult {
                filename,
                text: "[PDF appears to be corrupt or malformed.]".to_string(),
                page_count: 0,
            };
        }
        Err(e) => {
            tracing::warn!(file_ext = %file_ext, error = %e, "OCR: PDF task failed");
            return OcrPageResult {
                filename,
                text: format!("[PDF processing failed unexpectedly: {e}]"),
                page_count: 0,
            };
        }
    };

    // Case 1: pdf-extract yielded 0 pages (e.g. empty/unextractable page tree) —
    // fall back to full pdfium rasterization.
    if native_pages.is_empty() {
        tracing::info!(
            file_ext = %file_ext,
            "OCR: PDF yielded 0 native pages — trying pdfium rasterization"
        );
        let path_buf = path.to_path_buf();
        let render_res =
            tokio::task::spawn_blocking(move || render_pages(&path_buf, None, max_ocr_pages)).await;
        return match render_res {
            Ok(Ok(rendered)) => {
                let RenderedPdfPages {
                    pages: rendered_pages,
                    total_pages,
                } = rendered;
                let page_count = rendered_pages.len();
                if page_count == 0 {
                    return OcrPageResult {
                        filename,
                        text: "[No text found in this PDF.]".to_string(),
                        page_count: 0,
                    };
                }
                let mut pages: Vec<String> = Vec::with_capacity(page_count + 1);
                for (page_num, png_bytes) in rendered_pages {
                    let page_text =
                        match ocr_image_bytes(&png_bytes, "png", ocr_model, provider).await {
                            Ok(t) if !t.is_empty() => t,
                            Ok(_) => "[No text detected on this page.]".to_string(),
                            Err(e) => {
                                tracing::warn!(
                                    file_ext = %file_ext,
                                    page = page_num,
                                    error_kind = ocr_error_category(&e),
                                    "OCR: page failed"
                                );
                                format!("[Page OCR failed: {e}]")
                            }
                        };
                    pages.push(format!("--- Page {page_num} ---\n{page_text}"));
                }
                if total_pages > page_count {
                    pages.push(format!(
                        "[Truncated: only the first {page_count} of {total_pages} pages were OCR'd.]"
                    ));
                }
                let text = pages.join("\n\n");
                tracing::info!(
                    file_ext = %file_ext,
                    pages = page_count,
                    total_pages,
                    chars = text.len(),
                    "OCR: scanned PDF OCR'd via pdfium"
                );
                OcrPageResult {
                    filename,
                    text,
                    page_count,
                }
            }
            Ok(Err(msg)) => {
                tracing::warn!(file_ext = %file_ext, reason = %msg, "OCR: pdfium rasterization failed");
                OcrPageResult {
                    filename,
                    text: msg,
                    page_count: 0,
                }
            }
            Err(e) => {
                tracing::warn!(file_ext = %file_ext, error = %e, "OCR: pdfium render task failed");
                OcrPageResult {
                    filename,
                    text: format!("[PDF rendering task failed: {e}]"),
                    page_count: 0,
                }
            }
        };
    }

    let total_pages = native_pages.len();
    let sparse_pages: Vec<usize> = native_pages
        .iter()
        .enumerate()
        .filter_map(|(idx, text)| page_needs_ocr(text).then_some(idx + 1))
        .collect();

    // Case 2: Every page has rich native digital text — fast path, never loads
    // pdfium or calls the vision model.
    if sparse_pages.is_empty() {
        let text = native_pages.join("\n\n");
        tracing::info!(
            file_ext = %file_ext,
            pages = total_pages,
            chars = text.len(),
            "OCR: PDF native text extracted"
        );
        return OcrPageResult {
            filename,
            text,
            page_count: total_pages,
        };
    }

    // Case 3: Some or all pages are sparse (scanned, fax-stamped, watermarked,
    // or failed native text extraction).
    let total_sparse = sparse_pages.len();
    let pages_to_ocr: Vec<usize> = sparse_pages.iter().copied().take(max_ocr_pages).collect();
    let requested_set: std::collections::HashSet<usize> = pages_to_ocr.iter().copied().collect();
    let truncated_sparse = total_sparse.saturating_sub(pages_to_ocr.len());

    tracing::info!(
        file_ext = %file_ext,
        total_pages,
        native_pages = total_pages - total_sparse,
        ocr_pages = pages_to_ocr.len(),
        "OCR: hybrid/scanned PDF — rasterizing sparse pages via pdfium"
    );

    let path_buf = path.to_path_buf();
    let targets_for_render = pages_to_ocr.clone();
    let render_res = tokio::task::spawn_blocking(move || {
        render_pages(&path_buf, Some(&targets_for_render), max_ocr_pages)
    })
    .await;

    match render_res {
        Ok(Ok(rendered)) => {
            let rendered_total_pages = rendered.total_pages;
            let mut rendered_map: HashMap<usize, Vec<u8>> = rendered.pages.into_iter().collect();
            let effective_total_pages = total_pages.max(rendered_total_pages);
            let mut output_pages: Vec<String> = Vec::with_capacity(effective_total_pages + 1);
            let mut included_pages: usize = 0;
            let mut ocr_done: usize = 0;

            for (idx, native_text) in native_pages.iter().enumerate() {
                let page_num = idx + 1;
                if !page_needs_ocr(native_text) {
                    output_pages.push(format!("--- Page {page_num} ---\n{native_text}"));
                    included_pages += 1;
                } else if let Some(png_bytes) = rendered_map.remove(&page_num) {
                    let page_text =
                        match ocr_image_bytes(&png_bytes, "png", ocr_model, provider).await {
                            Ok(t) if !t.is_empty() => t,
                            Ok(_) if !native_text.is_empty() => native_text.clone(),
                            Ok(_) => "[No text detected on this page.]".to_string(),
                            Err(e) => {
                                tracing::warn!(
                                    file_ext = %file_ext,
                                    page = page_num,
                                    error_kind = ocr_error_category(&e),
                                    "OCR: page failed"
                                );
                                if !native_text.is_empty() {
                                    format!("{native_text}\n[Page OCR failed: {e}]")
                                } else {
                                    format!("[Page OCR failed: {e}]")
                                }
                            }
                        };
                    output_pages.push(format!("--- Page {page_num} ---\n{page_text}"));
                    included_pages += 1;
                    ocr_done += 1;
                } else if requested_set.contains(&page_num) {
                    // #87.9: requested non-truncated page absent from pdfium
                    // output — emit a page-level fallback notice instead of
                    // silently dropping the page, preserving any native text.
                    tracing::warn!(
                        file_ext = %file_ext,
                        page = page_num,
                        rendered_total_pages,
                        "OCR: requested PDF page was not rendered by pdfium"
                    );
                    let notice = "[Page could not be rendered for OCR.]";
                    let page_text = if !native_text.is_empty() {
                        format!("{native_text}\n{notice}")
                    } else {
                        notice.to_string()
                    };
                    output_pages.push(format!("--- Page {page_num} ---\n{page_text}"));
                    included_pages += 1;
                }
                // Sparse pages past `max_ocr_pages` are omitted here and
                // surfaced via the truncation notice below.
            }

            // #87.3 defense-in-depth: if pdfium reported more pages than the
            // native parser discovered, OCR any trailing rendered pages and
            // account for remaining unrendered trailing pages in the truncation
            // notice rather than silently dropping them.
            let mut unrendered_extra = 0usize;
            if rendered_total_pages > total_pages {
                for page_num in (total_pages + 1)..=rendered_total_pages {
                    if let Some(png_bytes) = rendered_map.remove(&page_num) {
                        let page_text =
                            match ocr_image_bytes(&png_bytes, "png", ocr_model, provider).await {
                                Ok(t) if !t.is_empty() => t,
                                Ok(_) => "[No text detected on this page.]".to_string(),
                                Err(e) => {
                                    tracing::warn!(
                                        file_ext = %file_ext,
                                        page = page_num,
                                        error_kind = ocr_error_category(&e),
                                        "OCR: page failed"
                                    );
                                    format!("[Page OCR failed: {e}]")
                                }
                            };
                        output_pages.push(format!("--- Page {page_num} ---\n{page_text}"));
                        included_pages += 1;
                        ocr_done += 1;
                    } else {
                        unrendered_extra += 1;
                    }
                }
            }

            let effective_total_sparse =
                total_sparse + rendered_total_pages.saturating_sub(total_pages);
            let effective_truncated_sparse = truncated_sparse + unrendered_extra;

            if effective_truncated_sparse > 0 {
                if effective_total_sparse == effective_total_pages {
                    output_pages.push(format!(
                        "[Truncated: only the first {ocr_done} of {effective_total_pages} pages were OCR'd.]"
                    ));
                } else {
                    output_pages.push(format!(
                        "[Truncated: only the first {ocr_done} of {effective_total_sparse} scanned pages were OCR'd.]"
                    ));
                }
            }

            let text = output_pages.join("\n\n");
            tracing::info!(
                file_ext = %file_ext,
                total_pages = effective_total_pages,
                pages = included_pages,
                ocr_pages = ocr_done,
                chars = text.len(),
                "OCR: hybrid/scanned PDF complete"
            );
            OcrPageResult {
                filename,
                text,
                page_count: included_pages,
            }
        }
        Ok(Err(msg)) => {
            let any_native_text = native_pages.iter().any(|p| !p.is_empty());
            if !any_native_text {
                tracing::warn!(file_ext = %file_ext, reason = %msg, "OCR: pdfium rasterization failed");
                return OcrPageResult {
                    filename,
                    text: msg,
                    page_count: 0,
                };
            }

            // Pdfium is unavailable (e.g. offline), but some/all pages have
            // native text — preserve native text rather than losing the whole
            // document, and flag EVERY sparse page (`page_needs_ocr == true`,
            // including fax-stamped/watermarked pages with short headers) with
            // `{msg}` so scanned content is never silently dropped (#87.4).
            tracing::warn!(
                file_ext = %file_ext,
                total_pages,
                sparse_pages = total_sparse,
                reason = %msg,
                "OCR: pdfium unavailable for sparse PDF pages; preserving native text"
            );
            if total_pages == 1 {
                return OcrPageResult {
                    filename,
                    text: format!("{}\n{msg}", native_pages[0]),
                    page_count: 1,
                };
            }
            let mut output_pages = Vec::with_capacity(total_pages);
            let mut recovered_pages = 0usize;
            for (idx, native_text) in native_pages.iter().enumerate() {
                let page_num = idx + 1;
                if !page_needs_ocr(native_text) {
                    output_pages.push(format!("--- Page {page_num} ---\n{native_text}"));
                    recovered_pages += 1;
                } else if native_text.is_empty() {
                    output_pages.push(format!("--- Page {page_num} ---\n{msg}"));
                } else {
                    output_pages.push(format!("--- Page {page_num} ---\n{native_text}\n{msg}"));
                    recovered_pages += 1;
                }
            }
            OcrPageResult {
                filename,
                text: output_pages.join("\n\n"),
                page_count: recovered_pages,
            }
        }
        Err(e) => {
            tracing::warn!(file_ext = %file_ext, error = %e, "OCR: pdfium render task failed");
            OcrPageResult {
                filename,
                text: format!("[PDF rendering task failed: {e}]"),
                page_count: 0,
            }
        }
    }
}

/// Per-format labels for [`run_extractor_blocking`] so the office-document
/// strategy arms share one code path with their own wording.
struct OfficeLabels {
    /// Log/event label ("docx", "xlsx").
    kind: &'static str,
    /// User-facing noun, mid-sentence case ("Word document", "spreadsheet").
    noun: &'static str,
    /// Text returned when extraction succeeded but found no content.
    empty_msg: &'static str,
}

/// Run a synchronous office-document extractor on the blocking pool with
/// panic isolation, mapping every outcome — ok / extract-error / extractor
/// panic / join-error — to a batch entry. One bad file must NOT abort the
/// whole batch.
async fn run_extractor_blocking(
    filename: &str,
    path: &Path,
    labels: &OfficeLabels,
    extract: impl FnOnce(&Path) -> Result<String, OcrError> + Send + 'static,
) -> OcrPageResult {
    let path_buf = path.to_path_buf();
    let outcome = tokio::task::spawn_blocking(move || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| extract(&path_buf)))
    })
    .await;
    let entry = |text: String, page_count: usize| OcrPageResult {
        filename: filename.to_string(),
        text,
        page_count,
    };
    match outcome {
        Ok(Ok(Ok(text))) => {
            if text.is_empty() {
                OcrPageResult {
                    text: labels.empty_msg.to_string(),
                    ..entry(String::new(), 0)
                }
            } else {
                tracing::info!(
                    kind = labels.kind,
                    chars = text.len(),
                    "OCR: text extracted"
                );
                entry(text, 1)
            }
        }
        Ok(Ok(Err(e))) => {
            tracing::warn!(
                kind = labels.kind,
                error_kind = ocr_error_category(&e),
                "OCR: extraction failed"
            );
            entry(format!("[Could not read {}: {e}]", labels.noun), 0)
        }
        Ok(Err(_)) => {
            tracing::warn!(kind = labels.kind, "OCR: parser panicked (corrupt file)");
            entry(
                format!(
                    "[{} appears to be corrupt or malformed.]",
                    capitalize(labels.noun)
                ),
                0,
            )
        }
        Err(e) => {
            tracing::warn!(kind = labels.kind, error = %e, "OCR: task failed");
            entry(
                format!(
                    "[{} processing failed unexpectedly: {e}]",
                    capitalize(labels.noun)
                ),
                0,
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

/// Extract text from a list of document file paths.
///
/// Each file is classified by extension and processed accordingly:
/// - Text files (txt/md/csv): read directly, no model call
/// - Images (png/jpg/jpeg/bmp/webp/tiff/tif): base64-encode and send to the
///   vision model (TIFF is converted to PNG first since vision models reject TIFF)
/// - PDFs: extract embedded text via pdf-extract; if empty (scanned PDF),
///   render pages via the bundled pdfium and OCR each through the vision model
/// - DOCX: extract text from word/document.xml via ZIP + quick-xml
/// - XLSX: extract cell values from all sheets via calamine
///
/// Returns one `OcrPageResult` per **successfully** processed file. Files that
/// error (read failure, model error, too large) are logged and skipped — the
/// caller sees which files succeeded via the returned vector. Duplicate paths
/// are deduplicated.
pub async fn extract_text(
    file_paths: &[String],
    ocr_model: &str,
    provider: Arc<dyn AiProvider>,
) -> Result<Vec<OcrPageResult>, OcrError> {
    let mut results = Vec::with_capacity(file_paths.len());
    let mut seen = std::collections::HashSet::new();

    for path_str in file_paths {
        // Dedup: skip if we've already processed this exact path.
        if !seen.insert(path_str.clone()) {
            continue;
        }

        let path = Path::new(path_str);
        let filename = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unknown".to_string());
        // Never log patient-derived filenames or arbitrary suffixes — log only
        // a closed allowlisted file-type category (#11 / R2-10).
        let file_ext = safe_ocr_file_type_label(path);

        if !path.exists() {
            tracing::warn!(file_ext = %file_ext, "OCR: file not found, skipping");
            results.push(OcrPageResult {
                filename,
                text: "[File not found. It may have been moved or deleted.]".to_string(),
                page_count: 0,
            });
            continue;
        }

        // Size guard: prevent OOM on huge files.
        let file_size = match path.metadata() {
            Ok(m) => m.len(),
            Err(e) => {
                tracing::warn!(file_ext = %file_ext, io_kind = ?e.kind(), "OCR: cannot read metadata, skipping");
                results.push(OcrPageResult {
                    filename,
                    text: format!("[Cannot read file properties: {e}]"),
                    page_count: 0,
                });
                continue;
            }
        };
        if file_size > MAX_OCR_FILE_BYTES {
            let limit_mb = MAX_OCR_FILE_BYTES / (1024 * 1024);
            let size_mb = file_size / (1024 * 1024);
            tracing::warn!(
                file_ext = %file_ext,
                size_bytes = file_size,
                limit_bytes = MAX_OCR_FILE_BYTES,
                "OCR: file exceeds size limit, returning error result"
            );
            // Return a result with an explanatory message so the user sees
            // WHY the file wasn't processed, rather than a silent skip.
            results.push(OcrPageResult {
                filename,
                text: format!(
                    "[File too large for OCR: {size_mb} MB exceeds the {limit_mb} MB limit.]"
                ),
                page_count: 0,
            });
            continue;
        }

        // Check for directories.
        if path.is_dir() {
            results.push(OcrPageResult {
                filename,
                text: "[Folders are not supported. Drop individual files.]".to_string(),
                page_count: 0,
            });
            continue;
        }

        // Check for empty files.
        if file_size == 0 {
            results.push(OcrPageResult {
                filename,
                text: "[File is empty (0 bytes).]".to_string(),
                page_count: 0,
            });
            continue;
        }

        let strategy = match classify(path) {
            Ok(s) => s,
            Err(e) => {
                let ext_str = path.extension().and_then(|e| e.to_str()).unwrap_or("");
                tracing::warn!(
                    file_ext = %file_ext,
                    error_kind = ocr_error_category(&e),
                    "OCR: unsupported file type"
                );
                results.push(OcrPageResult {
                    filename,
                    text: format!(
                        "[Unsupported file type: .{ext_str}. Supported: PDF, PNG, JPG, BMP, WebP, TIFF, TXT, MD, CSV, DOCX, XLSX.]"
                    ),
                    page_count: 0,
                });
                continue;
            }
        };

        // Each strategy extracts text independently. Errors are logged and
        // the file is skipped — one bad file must NOT abort the whole batch.
        match strategy {
            OcrStrategy::TextFile => match read_text_file(path) {
                Ok(text) => {
                    tracing::info!(file_ext = %file_ext, chars = text.len(), "OCR: text file read");
                    results.push(OcrPageResult {
                        filename,
                        text,
                        page_count: 1,
                    });
                }
                Err(e) => {
                    tracing::warn!(
                        file_ext = %file_ext,
                        error_kind = ocr_error_category(&e),
                        "OCR: text read failed"
                    );
                    results.push(OcrPageResult {
                        filename,
                        text: format!("[Could not read text file: {e}]"),
                        page_count: 0,
                    });
                    continue;
                }
            },
            OcrStrategy::Pdf => {
                results.push(
                    process_pdf_file(
                        path,
                        filename,
                        file_ext,
                        ocr_model,
                        &provider,
                        MAX_PDF_OCR_PAGES,
                        render_pdf_pages_selected,
                    )
                    .await,
                );
            }
            OcrStrategy::Docx => {
                results.push(
                    run_extractor_blocking(
                        &filename,
                        path,
                        &OfficeLabels {
                            kind: "docx",
                            noun: "Word document",
                            empty_msg: "[No text found in this Word document.]",
                        },
                        extract_docx_text,
                    )
                    .await,
                );
            }
            OcrStrategy::Xlsx => {
                results.push(
                    run_extractor_blocking(
                        &filename,
                        path,
                        &OfficeLabels {
                            kind: "xlsx",
                            noun: "spreadsheet",
                            empty_msg: "[No data found in this spreadsheet.]",
                        },
                        extract_xlsx_text,
                    )
                    .await,
                );
            }
            OcrStrategy::Image => {
                // Move the sync file read off the async executor.
                let path_buf = path.to_path_buf();
                let ext_str = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_lowercase())
                    .unwrap_or_else(|| "png".to_string());
                let is_tiff = ext_str == "tiff" || ext_str == "tif";

                if is_tiff {
                    // Decode ALL TIFF frames (multi-page fax TIFFs) to PNGs,
                    // capped at MAX_PDF_OCR_PAGES.
                    let decoded = match tokio::task::spawn_blocking(move || {
                        let raw = std::fs::read(&path_buf)
                            .map_err(|e| OcrError::ReadError(e.to_string()))?;
                        tiff_pages::decode_tiff_pages(&raw, MAX_PDF_OCR_PAGES)
                    })
                    .await
                    {
                        Ok(Ok(d)) => d,
                        Ok(Err(e)) => {
                            tracing::warn!(
                                file_ext = %file_ext,
                                error_kind = ocr_error_category(&e),
                                "OCR: TIFF decode failed"
                            );
                            results.push(OcrPageResult {
                                filename,
                                text: format!("[Could not read image file: {e}]"),
                                page_count: 0,
                            });
                            continue;
                        }
                        Err(e) => {
                            tracing::warn!(file_ext = %file_ext, error = %e, "OCR: TIFF task failed");
                            results.push(OcrPageResult {
                                filename,
                                text: format!("[Image processing failed unexpectedly: {e}]"),
                                page_count: 0,
                            });
                            continue;
                        }
                    };

                    let tiff_pages::DecodedTiffPages {
                        pages: decoded_pages,
                        total_pages,
                    } = decoded;

                    if total_pages == 1 && decoded_pages.len() == 1 {
                        let (_, png_bytes) = &decoded_pages[0];
                        tracing::info!(
                            file_ext = %file_ext,
                            bytes = png_bytes.len(),
                            "OCR: sending single-frame TIFF to vision model"
                        );
                        match ocr_image_bytes(png_bytes, "png", ocr_model, &provider).await {
                            Ok(text) => {
                                let text = if text.is_empty() {
                                    tracing::warn!(file_ext = %file_ext, "OCR: vision model returned empty text");
                                    "[No text detected in this image. The model may not have recognized any text, or the image quality may be too low.]".to_string()
                                } else {
                                    text
                                };
                                results.push(OcrPageResult {
                                    filename,
                                    text,
                                    page_count: 1,
                                });
                            }
                            Err(e) => {
                                tracing::warn!(
                                    file_ext = %file_ext,
                                    error_kind = ocr_error_category(&e),
                                    "OCR: vision model error"
                                );
                                results.push(OcrPageResult {
                                    filename,
                                    text: format!(
                                        "[Vision model error: {e}. Check that your OCR model is running.]"
                                    ),
                                    page_count: 0,
                                });
                            }
                        }
                    } else {
                        let page_count = decoded_pages.len();
                        tracing::info!(
                            file_ext = %file_ext,
                            pages = page_count,
                            total_pages,
                            "OCR: sending multi-page TIFF frames to vision model"
                        );
                        let mut pages: Vec<String> = Vec::with_capacity(page_count + 1);
                        for (page_num, png_bytes) in decoded_pages {
                            let page_text = match ocr_image_bytes(
                                &png_bytes, "png", ocr_model, &provider,
                            )
                            .await
                            {
                                Ok(t) if !t.is_empty() => t,
                                Ok(_) => "[No text detected on this page.]".to_string(),
                                Err(e) => {
                                    tracing::warn!(
                                        file_ext = %file_ext,
                                        page = page_num,
                                        error_kind = ocr_error_category(&e),
                                        "OCR: TIFF page failed"
                                    );
                                    format!("[Page OCR failed: {e}]")
                                }
                            };
                            pages.push(format!("--- Page {page_num} ---\n{page_text}"));
                        }
                        if total_pages > page_count {
                            pages.push(format!(
                                "[Truncated: only the first {page_count} of \
                                 {total_pages} pages were OCR'd.]"
                            ));
                        }
                        let text = pages.join("\n\n");
                        tracing::info!(
                            file_ext = %file_ext,
                            pages = page_count,
                            total_pages,
                            chars = text.len(),
                            "OCR: multi-page TIFF OCR'd"
                        );
                        results.push(OcrPageResult {
                            filename,
                            text,
                            page_count,
                        });
                    }
                    continue;
                }

                let ext_for_url = ext_str.as_str();
                let image_data = match tokio::task::spawn_blocking(move || {
                    std::fs::read(&path_buf).map_err(|e| OcrError::ReadError(e.to_string()))
                })
                .await
                {
                    Ok(Ok(data)) => data,
                    Ok(Err(e)) => {
                        tracing::warn!(
                            file_ext = %file_ext,
                            error_kind = ocr_error_category(&e),
                            "OCR: image read/convert failed"
                        );
                        results.push(OcrPageResult {
                            filename,
                            text: format!("[Could not read image file: {e}]"),
                            page_count: 0,
                        });
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(file_ext = %file_ext, error = %e, "OCR: image task failed");
                        results.push(OcrPageResult {
                            filename,
                            text: format!("[Image processing failed unexpectedly: {e}]"),
                            page_count: 0,
                        });
                        continue;
                    }
                };

                tracing::info!(file_ext = %file_ext, bytes = image_data.len(), "OCR: sending image to vision model");
                match ocr_image_bytes(&image_data, ext_for_url, ocr_model, &provider).await {
                    Ok(text) => {
                        let text = if text.is_empty() {
                            tracing::warn!(file_ext = %file_ext, "OCR: vision model returned empty text");
                            "[No text detected in this image. The model may not have recognized any text, or the image quality may be too low.]".to_string()
                        } else {
                            text
                        };
                        results.push(OcrPageResult {
                            filename,
                            text,
                            page_count: 1,
                        });
                    }
                    Err(e) => {
                        tracing::warn!(
                            file_ext = %file_ext,
                            error_kind = ocr_error_category(&e),
                            "OCR: vision model error"
                        );
                        results.push(OcrPageResult {
                            filename,
                            text: format!(
                                "[Vision model error: {e}. Check that your OCR model is running.]"
                            ),
                            page_count: 0,
                        });
                        continue;
                    }
                }
            }
        }
    }

    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdfium_asset_has_pinned_hash() {
        let (asset, _, _) = pdfium_target();
        assert!(
            pdfium_sha256(asset).is_some(),
            "no pinned SHA-256 for this platform's pdfium asset {asset} at {PDFIUM_BIN_VERSION} \
             — a version bump must regenerate PDFIUM_SHA256"
        );
    }

    fn build_synthetic_pdfium_tgz(member: &str, body: &[u8]) -> Vec<u8> {
        use flate2::Compression;
        use flate2::write::GzEncoder;

        let gz = GzEncoder::new(Vec::new(), Compression::default());
        let mut tar = tar::Builder::new(gz);
        let mut header = tar::Header::new_gnu();
        header.set_path(member).expect("set_path");
        header.set_size(body.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append(&header, body).expect("append");
        let gz = tar.into_inner().expect("into_inner");
        gz.finish().expect("finish")
    }

    fn install_synthetic_pdfium(data_dir: &Path, body: &[u8]) -> std::path::PathBuf {
        let (asset, member, lib_name) = pdfium_target();
        let archive_sha = pdfium_sha256(asset).expect("pinned archive sha256");
        let tgz = build_synthetic_pdfium_tgz(member, body);
        install_pdfium_from_tgz_bytes(
            &data_dir.join("pdfium"),
            &tgz,
            asset,
            member,
            lib_name,
            archive_sha,
            false,
        )
        .expect("install synthetic pdfium")
    }

    #[test]
    fn pdfium_cache_valid_binary_passes_verification_and_enforces_0700_dir() {
        let data_dir = tempfile::tempdir().unwrap();
        let pdfium_dir = install_synthetic_pdfium(data_dir.path(), b"synthetic-pdfium-bytes");
        let (_, _, lib_name) = pdfium_target();

        assert_eq!(cached_pdfium_dir(data_dir.path()), Some(pdfium_dir.clone()));
        assert_eq!(
            verify_pdfium_dir(&pdfium_dir).expect("valid cache verifies"),
            pdfium_dir.join(lib_name)
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::symlink_metadata(&pdfium_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700, "pdfium cache dir must be 0700");

            let receipt_mode = std::fs::symlink_metadata(pdfium_dir.join(PDFIUM_INTEGRITY_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(receipt_mode, 0o600, "integrity receipt must be 0600");

            // A pre-existing looser 0755 dir must be tightened to 0700.
            std::fs::set_permissions(&pdfium_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            ensure_private_pdfium_dir(&pdfium_dir).unwrap();
            let tightened = std::fs::symlink_metadata(&pdfium_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(tightened, 0o700, "existing pdfium dir must tighten to 0700");
        }
    }

    #[test]
    fn pdfium_cache_rejects_one_byte_tampered_binary_before_dlopen() {
        let data_dir = tempfile::tempdir().unwrap();
        let pdfium_dir = install_synthetic_pdfium(data_dir.path(), b"authentic-pdfium-library");
        let (_, _, lib_name) = pdfium_target();
        let lib_path = pdfium_dir.join(lib_name);

        // Flip 1 byte while preserving exact file size.
        let mut bytes = std::fs::read(&lib_path).unwrap();
        bytes[0] ^= 0x01;
        std::fs::write(&lib_path, &bytes).unwrap();

        assert_eq!(
            cached_pdfium_dir(data_dir.path()),
            None,
            "1-byte tampered library must not pass cached_pdfium_dir"
        );
        let err = verify_pdfium_dir(&pdfium_dir).expect_err("tampered binary must fail");
        assert!(
            err.contains("SHA-256"),
            "expected SHA-256 verification error, got: {err}"
        );
        let init_err = init_pdfium(&pdfium_dir).expect_err("init_pdfium must reject before dlopen");
        assert!(
            init_err.contains("SHA-256"),
            "init_pdfium must fail on SHA-256 before dlopen, got: {init_err}"
        );
    }

    #[test]
    fn pdfium_cache_rejects_missing_or_mismatched_integrity_receipt() {
        let data_dir = tempfile::tempdir().unwrap();
        let pdfium_dir = install_synthetic_pdfium(data_dir.path(), b"authentic-pdfium-library");
        let receipt_path = pdfium_dir.join(PDFIUM_INTEGRITY_FILE);

        // Tamper receipt archive_sha256 (compiled-in archive pin mismatch).
        let mut receipt: PdfiumIntegrityReceipt =
            serde_json::from_slice(&std::fs::read(&receipt_path).unwrap()).unwrap();
        receipt.archive_sha256 = "0".repeat(64);
        std::fs::write(&receipt_path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        assert_eq!(cached_pdfium_dir(data_dir.path()), None);
        assert!(verify_pdfium_dir(&pdfium_dir).is_err());

        // Legacy cache with only `.version` + binary and no `.integrity.json` must fail closed.
        std::fs::remove_file(&receipt_path).unwrap();
        assert_eq!(cached_pdfium_dir(data_dir.path()), None);
        assert!(verify_pdfium_dir(&pdfium_dir).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pdfium_cache_rejects_symlinked_binary_and_symlinked_cache_dir() {
        use std::os::unix::fs::symlink;

        let data_dir = tempfile::tempdir().unwrap();
        let pdfium_dir = install_synthetic_pdfium(data_dir.path(), b"authentic-pdfium-library");
        let (_, _, lib_name) = pdfium_target();
        let lib_path = pdfium_dir.join(lib_name);

        // Move the real library aside and replace it with a symlink to the
        // exact same bytes (matching size & SHA-256). Must still be rejected.
        let decoy = data_dir.path().join("real-copy.bin");
        std::fs::rename(&lib_path, &decoy).unwrap();
        symlink(&decoy, &lib_path).unwrap();

        assert_eq!(
            cached_pdfium_dir(data_dir.path()),
            None,
            "symlinked library must be rejected"
        );
        let err = verify_pdfium_dir(&pdfium_dir).expect_err("symlinked lib must fail");
        assert!(err.contains("symlink"), "unexpected error: {err}");
        let init_err = init_pdfium(&pdfium_dir).expect_err("init_pdfium must reject symlinked lib");
        assert!(init_err.contains("symlink"), "unexpected error: {init_err}");

        // Restore real file, then verify symlinked `.integrity.json` is rejected.
        std::fs::remove_file(&lib_path).unwrap();
        std::fs::rename(&decoy, &lib_path).unwrap();
        assert!(verify_pdfium_dir(&pdfium_dir).is_ok());

        let receipt_path = pdfium_dir.join(PDFIUM_INTEGRITY_FILE);
        let receipt_decoy = data_dir.path().join("receipt-copy.json");
        std::fs::rename(&receipt_path, &receipt_decoy).unwrap();
        symlink(&receipt_decoy, &receipt_path).unwrap();
        assert_eq!(cached_pdfium_dir(data_dir.path()), None);
        assert!(verify_pdfium_dir(&pdfium_dir).is_err());

        // Restore receipt, then replace the `pdfium/` cache directory itself
        // with a symlink to a valid directory. Must fail closed everywhere
        // (including `ensure_pdfium_available` without hitting the network).
        std::fs::remove_file(&receipt_path).unwrap();
        std::fs::rename(&receipt_decoy, &receipt_path).unwrap();
        assert!(verify_pdfium_dir(&pdfium_dir).is_ok());

        let real_target_dir = data_dir.path().join("real-pdfium-dir");
        std::fs::rename(&pdfium_dir, &real_target_dir).unwrap();
        symlink(&real_target_dir, &pdfium_dir).unwrap();

        assert_eq!(cached_pdfium_dir(data_dir.path()), None);
        assert!(verify_pdfium_dir(&pdfium_dir).is_err());
        assert!(ensure_private_pdfium_dir(&pdfium_dir).is_err());
        let avail_err = ensure_pdfium_available(data_dir.path())
            .await
            .expect_err("symlinked cache dir must fail closed");
        assert!(
            avail_err.contains("symlink"),
            "expected symlink error, got: {avail_err}"
        );
    }

    #[test]
    fn text_file_passthrough_reads_content() {
        let dir = tempfile::NamedTempFile::new().unwrap();
        let path = dir.path().with_extension("txt");
        std::fs::write(&path, "Lab Results\nHbA1c: 7.2%").unwrap();
        let text = read_text_file(&path).unwrap();
        assert!(text.contains("HbA1c: 7.2%"));
    }

    #[test]
    fn classify_txt_is_text_file() {
        let path = Path::new("report.txt");
        assert_eq!(classify(path).unwrap(), OcrStrategy::TextFile);
    }

    #[test]
    fn classify_png_is_image() {
        let path = Path::new("scan.png");
        assert_eq!(classify(path).unwrap(), OcrStrategy::Image);
    }

    #[test]
    fn classify_pdf_is_pdf() {
        let path = Path::new("doc.pdf");
        assert_eq!(classify(path).unwrap(), OcrStrategy::Pdf);
    }

    #[test]
    fn classify_docx_is_office() {
        let path = Path::new("doc.docx");
        assert_eq!(classify(path).unwrap(), OcrStrategy::Docx);
    }

    /// End-to-end over a real ZIP: pins the quick-xml 0.41 migration
    /// (decode + escape::unescape) — entities must come out unescaped and
    /// paragraph ends must become newlines.
    #[test]
    fn extract_docx_text_unescapes_entities_and_splits_paragraphs() {
        use std::io::Write;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("test.docx");
        let file = std::fs::File::create(&path).expect("create docx");
        let mut zip = zip::ZipWriter::new(file);
        zip.start_file(
            "word/document.xml",
            zip::write::SimpleFileOptions::default(),
        )
        .expect("start entry");
        zip.write_all(
            b"<w:document><w:body>\
              <w:p><w:r><w:t>Chest pain &amp; shortness of breath</w:t></w:r></w:p>\
              <w:p><w:r><w:t>Second line</w:t></w:r></w:p>\
              </w:body></w:document>",
        )
        .expect("write xml");
        zip.finish().expect("finish zip");

        let text = extract_docx_text(&path).expect("extract");
        assert!(
            text.contains("Chest pain & shortness of breath"),
            "entity must be unescaped, got: {text:?}"
        );
        assert!(
            text.contains('\n'),
            "paragraph break must be a newline, got: {text:?}"
        );
        assert!(text.contains("Second line"), "got: {text:?}");
    }

    #[test]
    fn resolves_xml_entities() {
        assert_eq!(resolve_xml_entity("amp").as_deref(), Some("&"));
        assert_eq!(resolve_xml_entity("#38").as_deref(), Some("&"));
        assert_eq!(resolve_xml_entity("#x26").as_deref(), Some("&"));
        assert_eq!(resolve_xml_entity("#x1F600").as_deref(), Some("😀"));
        assert_eq!(resolve_xml_entity("nbsp"), None, "unknown entities skip");
    }

    #[test]
    fn classify_xlsx_is_office() {
        let path = Path::new("sheet.xlsx");
        assert_eq!(classify(path).unwrap(), OcrStrategy::Xlsx);
    }

    #[test]
    fn classify_tiff_is_image() {
        let path = Path::new("scan.tiff");
        assert_eq!(classify(path).unwrap(), OcrStrategy::Image);
    }

    #[test]
    fn build_image_ocr_request_has_multipart_content() {
        let req = build_image_ocr_request("data:image/png;base64,iVBOR=", "glm-ocr");
        assert_eq!(req.model, "glm-ocr");
        assert_eq!(req.messages.len(), 1);
        assert_eq!(req.messages[0].role, Role::User);
        match &req.messages[0].content {
            MessageContent::Parts(parts) => {
                assert_eq!(parts.len(), 2, "should have text + image parts");
                assert!(matches!(parts[0], ContentPart::Text { .. }));
                assert!(matches!(parts[1], ContentPart::ImageUrl { .. }));
            }
            other => panic!("expected Parts, got {other:?}"),
        }
        assert!(req.system_prompt.is_some());
    }

    /// The generation cap is load-bearing (2026-09-08 pipeline review): an
    /// echo-looping model runs unbounded until the 120 s per-file timeout
    /// without it — one knee-report capture produced 2,421 lines. 4096 is
    /// comfortably above any real single-page extraction.
    #[test]
    fn build_image_ocr_request_caps_generation() {
        let req = build_image_ocr_request("data:image/png;base64,iVBOR=", "glm-ocr");
        assert_eq!(req.max_tokens, Some(OCR_MAX_TOKENS));
        assert_eq!(OCR_MAX_TOKENS, 4096);
    }

    /// The prompt asks for single-output extraction — the source-level half
    /// of the echo mitigation (the cleaner is the fallback half).
    #[test]
    fn ocr_system_prompt_forbids_repetition() {
        let lower = OCR_SYSTEM_PROMPT.to_lowercase();
        assert!(
            lower.contains("exactly once"),
            "prompt must demand single output: {OCR_SYSTEM_PROMPT}"
        );
        assert!(
            lower.contains("repeat") || lower.contains("echo"),
            "prompt must forbid repetition: {OCR_SYSTEM_PROMPT}"
        );
    }

    #[test]
    fn encode_image_as_data_url_produces_valid_prefix() {
        let data = b"\x89PNG\r\n\x1a\n"; // PNG magic bytes
        let url = encode_image_as_data_url(data, "png");
        assert!(url.starts_with("data:image/png;base64,"));
    }

    #[tokio::test]
    async fn extract_pdf_text_from_real_pdf() {
        // Build a structurally valid PDF with lopdf containing the text
        // "Hello PDF". Hand-crafted minimal PDFs (incorrect xref offsets)
        // are rejected by pdf-extract, so we use a proper builder.
        use lopdf::content::{Content, Operation};
        use lopdf::{Dictionary, Document, Object, Stream, dictionary};

        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let content = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![100.into(), 700.into()]),
                Operation::new("Tj", vec![Object::string_literal("Hello PDF")]),
                Operation::new("ET", vec![]),
            ],
        };
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
        });
        let pages = Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            ("Kids", Object::Array(vec![Object::Reference(page_id)])),
            ("Count", Object::Integer(1)),
            ("Resources", Object::Reference(resources_id)),
            (
                "MediaBox",
                Object::Array(vec![
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Integer(612),
                    Object::Integer(792),
                ]),
            ),
        ]);
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        doc.compress();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.pdf");
        doc.save(&path).unwrap();

        let text = extract_pdf_text(&path).expect("parse the synthetic text PDF");
        assert!(
            text.contains("Hello PDF"),
            "expected fixture text was not extracted"
        );

        // Exercise the actual async PDF-import path too, not just its test helper.
        // A nonempty text layer must not call the vision provider or pdfium.
        let provider: Arc<dyn AiProvider> = Arc::new(NullProvider);
        let results = extract_text(&[path.to_string_lossy().to_string()], "unused", provider)
            .await
            .expect("import the synthetic PDF");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].filename, "test.pdf");
        assert_eq!(results[0].page_count, 1);
        assert!(results[0].text.contains("Hello PDF"));
    }

    #[tokio::test]
    async fn malformed_pdf_reports_failure_and_preserves_the_next_file() {
        let dir = tempfile::tempdir().unwrap();
        let broken = dir.path().join("broken.pdf");
        let next = dir.path().join("next.txt");
        std::fs::write(&broken, b"%PDF-1.5\nnot a valid PDF object tree\n").unwrap();
        std::fs::write(&next, "synthetic next document").unwrap();
        let provider: Arc<dyn AiProvider> = Arc::new(NullProvider);
        let results = extract_text(
            &[
                broken.to_string_lossy().to_string(),
                next.to_string_lossy().to_string(),
            ],
            "unused",
            provider,
        )
        .await
        .expect("one malformed input must not abort the import batch");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].filename, "broken.pdf");
        assert_eq!(results[0].page_count, 0);
        assert!(results[0].text.starts_with("[PDF could not be parsed:"));
        assert_eq!(results[1].text, "synthetic next document");
        assert_eq!(results[1].page_count, 1);
    }

    /// Builds a PDF whose object 6 is a compressed object inside object
    /// stream 8, while object stream 8's `/Length` is an indirect reference
    /// to object 6: resolving the stream length requires decompressing the
    /// very stream whose length is being resolved — a reference cycle
    /// through an object stream.
    ///
    /// lopdf 0.42's `get_compressed_object` drops the caller's
    /// `already_seen` set, so this recursed without bound and overflowed the
    /// stack (`catch_unwind` cannot catch a stack overflow — the process
    /// aborts). lopdf 0.46+ threads the set through, resolves the cycle to a
    /// `ReferenceCycle` error, and the page text layer still extracts.
    fn build_object_stream_reference_cycle_pdf() -> Vec<u8> {
        let content_stream: &[u8] = b"BT /F1 24 Tf 72 700 Td (Hello PDF) Tj ET";
        // Object 6 has no direct body: it lives compressed inside object
        // stream 8. Object 7 is the xref stream, appended last so its offset
        // is known before the entry table is built.
        let objs: Vec<(u32, Vec<u8>)> = vec![
            (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
            (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
            (
                3,
                b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
/Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>"
                    .to_vec(),
            ),
            (
                4,
                [
                    b"<< /Length ".to_vec(),
                    content_stream.len().to_string().into_bytes(),
                    b" >>\nstream\n".to_vec(),
                    content_stream.to_vec(),
                    b"\nendstream".to_vec(),
                ]
                .concat(),
            ),
            (
                5,
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            ),
            (
                8,
                // /Length 6 0 R is the cycle: object 6 lives in this stream.
                b"<< /Type /ObjStm /N 1 /First 4 /Length 6 0 R >>\nstream\n\
6 0 << /Self 6 0 R >>\nendstream"
                    .to_vec(),
            ),
        ];

        let mut out: Vec<u8> = b"%PDF-1.5\n".to_vec();
        let mut offsets: std::collections::BTreeMap<u32, usize> = std::collections::BTreeMap::new();
        for (num, body) in &objs {
            offsets.insert(*num, out.len());
            out.extend_from_slice(format!("{num} 0 obj\n").as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }

        // Xref stream (object 7). W = [1 4 1]: one type byte, a 4-byte field,
        // a 1-byte field; entries cover object numbers 0..=8.
        offsets.insert(7, out.len());
        let mut entries: Vec<u8> = Vec::new();
        for num in 0u32..=8 {
            let (etype, field2, field3): (u8, u32, u8) = match num {
                0 => (0, 0, 0xFF), // free head
                6 => (2, 8, 0),    // compressed in ObjStm 8, index 0
                7 => (1, 0, 0),    // patched below with the stream's offset
                n => (1, *offsets.get(&n).unwrap() as u32, 0),
            };
            entries.push(etype);
            entries.extend_from_slice(&field2.to_be_bytes());
            entries.push(field3);
        }
        let off7 = *offsets.get(&7).unwrap() as u32;
        entries[7 * 6 + 1..7 * 6 + 5].copy_from_slice(&off7.to_be_bytes());

        out.extend_from_slice(
            format!(
                "7 0 obj\n<< /Type /XRef /Size 9 /Root 1 0 R /W [1 4 1] /Length {} >>\nstream\n",
                entries.len()
            )
            .as_bytes(),
        );
        out.extend_from_slice(&entries);
        out.extend_from_slice(b"\nendstream\nendobj\n");
        out.extend_from_slice(format!("startxref\n{off7}\n%%EOF\n").as_bytes());
        out
    }

    #[tokio::test]
    async fn object_stream_reference_cycle_pdf_does_not_hang_or_crash_the_batch() {
        let dir = tempfile::tempdir().unwrap();
        let cycle = dir.path().join("cycle.pdf");
        std::fs::write(&cycle, build_object_stream_reference_cycle_pdf()).unwrap();
        let next = dir.path().join("next.txt");
        std::fs::write(&next, "synthetic next document").unwrap();

        // On the pre-fork runtime (pdf-extract 0.12.1 over lopdf 0.42) this
        // call stack-overflows and the whole test binary aborts — the exact
        // production hazard: MAX_OCR_FILE_BYTES bounds input size and
        // catch_unwind covers panics, but neither covers a stack overflow.
        // On lopdf 0.46+ the cycle resolves to an error, the cycle object is
        // inert, and the page text layer still extracts.
        let provider: Arc<dyn AiProvider> = Arc::new(NullProvider);
        let results = extract_text(
            &[
                cycle.to_string_lossy().to_string(),
                next.to_string_lossy().to_string(),
            ],
            "unused",
            provider,
        )
        .await
        .expect("a crafted cycle PDF must not hang or abort the import batch");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].filename, "cycle.pdf");
        assert_eq!(results[0].page_count, 1);
        assert!(
            results[0].text.contains("Hello PDF"),
            "cycle PDF text layer should extract, got {:?}",
            results[0].text
        );
        assert_eq!(results[1].text, "synthetic next document");
        assert_eq!(results[1].page_count, 1);
    }

    /// Writes a one-page "Hello PDF" PDF encrypted V2/RC4-128 with an EMPTY
    /// owner password and user password `USERPW` — readable by pdftotext, but
    /// pdf-extract 0.12.1 over lopdf 0.42 returned Ok("") for it (a clean
    /// text layer silently misread as a scanned PDF). Shared by the async
    /// unit test and the release-profile subprocess probe.
    fn write_encrypted_hello_pdf(path: &std::path::Path) {
        use lopdf::content::{Content, Operation};
        use lopdf::{
            Dictionary, Document, EncryptionState, EncryptionVersion, Object, Permissions, Stream,
            dictionary,
        };

        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let content = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![100.into(), 700.into()]),
                Operation::new("Tj", vec![Object::string_literal("Hello PDF")]),
                Operation::new("ET", vec![]),
            ],
        };
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
        });
        let pages = Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            ("Kids", Object::Array(vec![Object::Reference(page_id)])),
            ("Count", Object::Integer(1)),
            ("Resources", Object::Reference(resources_id)),
            (
                "MediaBox",
                Object::Array(vec![
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Integer(612),
                    Object::Integer(792),
                ]),
            ),
        ]);
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        // The trailer /ID is part of the encryption key derivation.
        doc.trailer.set(
            "ID",
            vec![
                Object::string_literal(b"0123456789abcdef".to_vec()),
                Object::string_literal(b"0123456789abcdef".to_vec()),
            ],
        );

        let state = EncryptionState::try_from(EncryptionVersion::V2 {
            document: &doc,
            owner_password: "",
            user_password: "USERPW",
            key_length: 128,
            permissions: Permissions::PRINTABLE | Permissions::COPYABLE,
        })
        .expect("build encryption state");
        doc.encrypt(&state).expect("encrypt fixture");
        doc.save(path).unwrap();
    }

    #[tokio::test]
    async fn encrypted_pdf_with_empty_owner_password_yields_its_text_layer() {
        // lopdf 0.46+ recovers the text with the empty (owner) password,
        // extending the "Ok(\"\") is not success" contract from the plain
        // fixture to the encrypted-with-text-layer class.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("encrypted.pdf");
        write_encrypted_hello_pdf(&path);

        // Sync helper first: an encrypted PDF whose text layer decrypts with
        // the empty owner password must not silently yield "".
        let text = extract_pdf_text(&path).expect("parse the encrypted text PDF");
        assert!(
            text.contains("Hello PDF"),
            "encrypted fixture text was not extracted, got {text:?}"
        );

        // Async production path: a recovered text layer must not fall through
        // to the scanned-PDF branch (NullProvider errors on any vision call).
        let provider: Arc<dyn AiProvider> = Arc::new(NullProvider);
        let results = extract_text(&[path.to_string_lossy().to_string()], "unused", provider)
            .await
            .expect("import the encrypted PDF");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].filename, "encrypted.pdf");
        assert_eq!(results[0].page_count, 1);
        assert!(results[0].text.contains("Hello PDF"));
    }

    /// Writes a one-page PDF with a real "Hello PDF" text layer plus a `Do`
    /// referencing an /Image XObject whose stream is the 20 poison bytes that
    /// lopdf 0.46+ decodes into a zero-arity `c` operator (lopdf 0.42 decoded
    /// them to zero operators). Before the fork's /Subtype /Form guard the
    /// poison bytes reached `process_stream` and its operand indexing
    /// panicked. Shared by the async unit test and the release-profile
    /// subprocess probe.
    fn write_garbage_xobject_pdf(path: &std::path::Path) {
        use lopdf::content::{Content, Operation};
        use lopdf::{Dictionary, Document, Object, Stream, dictionary};

        let poison: Vec<u8> = vec![
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x63, 0xff, 0x9d, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x63, 0xff, 0x9d, 0x00,
        ];
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 2,
                "Height" => 2,
                "ColorSpace" => "DeviceGray",
                "BitsPerComponent" => 8,
            },
            poison,
        ));
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
            "XObject" => dictionary! { "Im1" => image_id },
        });
        let content = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![100.into(), 700.into()]),
                Operation::new("Tj", vec![Object::string_literal("Hello PDF")]),
                Operation::new("ET", vec![]),
                Operation::new("Do", vec![Object::Name(b"Im1".to_vec())]),
            ],
        };
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
        });
        let pages = Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            ("Kids", Object::Array(vec![Object::Reference(page_id)])),
            ("Count", Object::Integer(1)),
            ("Resources", Object::Reference(resources_id)),
            (
                "MediaBox",
                Object::Array(vec![
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Integer(612),
                    Object::Integer(792),
                ]),
            ),
        ]);
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        doc.compress();
        doc.save(path).unwrap();
    }

    #[tokio::test]
    async fn crafted_xobject_garbage_pdf_extracts_text_layer_and_preserves_the_next_file() {
        // The fork's `Do` handler now skips XObjects whose /Subtype is not
        // /Form (and `process_stream` skips under-arity operators), so the
        // poison bytes below never reach operator dispatch: the file's real
        // text layer extracts and the batch continues — the same outcome the
        // pre-bump runtime (lopdf 0.42) produced. On the pre-guard fork this
        // panicked per file in debug; in release (panic = "abort") it
        // SIGABRT-ed the whole process — the release-profile subprocess
        // probe below pins that it no longer does.
        let dir = tempfile::tempdir().unwrap();
        let garbage = dir.path().join("garbage-xobject.pdf");
        write_garbage_xobject_pdf(&garbage);
        let next = dir.path().join("next.txt");
        std::fs::write(&next, "synthetic next document").unwrap();

        let provider: Arc<dyn AiProvider> = Arc::new(NullProvider);
        let results = extract_text(
            &[
                garbage.to_string_lossy().to_string(),
                next.to_string_lossy().to_string(),
            ],
            "unused",
            provider,
        )
        .await
        .expect("a crafted XObject PDF must not abort the import batch");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].filename, "garbage-xobject.pdf");
        assert_eq!(results[0].page_count, 1);
        assert!(
            results[0].text.contains("Hello PDF"),
            "text layer should extract with the image XObject skipped, got {:?}",
            results[0].text
        );
        assert_eq!(results[1].text, "synthetic next document");
        assert_eq!(results[1].page_count, 1);
    }

    /// Release-profile subprocess regression for the user-PDF parser (Codie
    /// review run3496): the workspace `[profile.release]` sets
    /// `panic = "abort"`, which defeats the per-file `catch_unwind` inside
    /// `extract_text` — a parser panic aborts the whole process and takes the
    /// rest of the import batch with it. `cargo test` cannot cover this
    /// (cargo forces `panic = "unwind"` for test targets, so a caught panic
    /// passes even under `--release`), so this test builds
    /// `examples/ocr_release_batch.rs` with the REAL release profile and runs
    /// it as a subprocess over the same fixtures as the unit tests above,
    /// plus the public corpus PDF when `FERRISCRIBE_OCR_RELEASE_CORPUS_DIR`
    /// points at a directory holding `alternate-color-space.pdf`
    /// (sha256 bb11084997baf86b060491b40945eb1fd141fe0e5e3b897a4ecbc8c8db81268f).
    ///
    /// Asserts: exit code 0 (a parser panic would be SIGABRT), the probe
    /// binary really was built with panic=abort, every fixture yields its
    /// expected outcome, and the `BATCH-COMPLETE` sentinel is reached — i.e.
    /// a bad file fails per-file and the following file still runs.
    ///
    /// Env-gated (`FERRISCRIBE_OCR_RELEASE_PROBE=1`) because it shells out
    /// to cargo for a full release-profile build of the example (LTO +
    /// vendored SQLCipher; minutes) — it is a lane/pre-release verification,
    /// not part of the ordinary debug-profile suite.
    #[test]
    #[ignore = "env-gated: FERRISCRIBE_OCR_RELEASE_PROBE=1 (builds the release example via cargo)"]
    fn release_profile_parser_batch_does_not_abort() {
        if std::env::var("FERRISCRIBE_OCR_RELEASE_PROBE")
            .ok()
            .as_deref()
            != Some("1")
        {
            return;
        }
        let workspace_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("resolve workspace root");
        let build = std::process::Command::new(env!("CARGO"))
            .args([
                "build",
                "--release",
                "--example",
                "ocr_release_batch",
                "-p",
                "medical-processing",
                "--locked",
            ])
            .current_dir(&workspace_root)
            .status()
            .expect("spawn cargo build for the release example");
        assert!(
            build.success(),
            "cargo build --release --example ocr_release_batch failed"
        );

        let target_dir = std::env::var("CARGO_TARGET_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| workspace_root.join("target"));
        let bin = target_dir
            .join("release")
            .join("examples")
            .join("ocr_release_batch");
        assert!(
            bin.exists(),
            "release example binary not found at {}",
            bin.display()
        );

        let dir = tempfile::tempdir().unwrap();
        let garbage = dir.path().join("garbage-xobject.pdf");
        write_garbage_xobject_pdf(&garbage);
        let encrypted = dir.path().join("encrypted.pdf");
        write_encrypted_hello_pdf(&encrypted);
        let cycle = dir.path().join("cycle.pdf");
        std::fs::write(&cycle, build_object_stream_reference_cycle_pdf()).unwrap();
        let broken = dir.path().join("broken.pdf");
        std::fs::write(&broken, b"%PDF-1.5\nnot a valid PDF object tree\n").unwrap();
        let next = dir.path().join("next.txt");
        std::fs::write(&next, "synthetic next document").unwrap();

        let corpus = std::env::var("FERRISCRIBE_OCR_RELEASE_CORPUS_DIR")
            .ok()
            .map(std::path::PathBuf::from)
            .map(|d| d.join("alternate-color-space.pdf"))
            .filter(|p| p.exists());

        let mut batch: Vec<std::path::PathBuf> = vec![garbage, encrypted, cycle, broken, next];
        let has_corpus = corpus.is_some();
        if let Some(corpus) = corpus {
            batch.insert(1, corpus);
        }

        let mut child = std::process::Command::new(&bin)
            .arg("--show-text")
            .args(&batch)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn the release batch probe");
        // A regression could hang instead of aborting (e.g. an object-stream
        // cycle looping without overflowing), so bound the run: the test must
        // fail loudly on a hang too, not just on a signal.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if std::time::Instant::now() > deadline {
                        let _ = child.kill();
                        panic!("release batch probe exceeded the 600s deadline (hung)");
                    }
                    std::thread::sleep(std::time::Duration::from_millis(250));
                }
                Err(e) => panic!("failed to poll the probe process: {e}"),
            }
        };
        let output = child.wait_with_output().expect("collect probe output");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            status.code(),
            Some(0),
            "release probe exited with a signal (parser panic under panic=abort); stderr:\n{stderr}"
        );
        assert!(
            stdout.contains("panic_abort=true"),
            "probe binary was not built with panic=abort; stdout:\n{stdout}"
        );
        let sentinel = format!("BATCH-COMPLETE files={}", batch.len());
        assert!(
            stdout.contains(&sentinel),
            "batch sentinel {sentinel:?} missing (abort or dropped result); stdout:\n{stdout}"
        );

        let line_for = |name: &str| {
            stdout
                .lines()
                .find(|l| l.starts_with(&format!("file={name} ")))
                .unwrap_or_else(|| panic!("no result line for {name}; stdout:\n{stdout}"))
                .to_string()
        };
        let field = |line: &str, key: &str| {
            line.split_whitespace()
                .find(|t| t.starts_with(key) && t.contains('='))
                .unwrap_or_else(|| panic!("no {key} field in {line:?}"))
                .split_once('=')
                .map(|(_, value)| value.to_string())
                .expect("split the field")
        };

        let garbage_line = line_for("garbage-xobject.pdf");
        assert_eq!(field(&garbage_line, "page_count"), "1", "{garbage_line}");
        assert!(garbage_line.contains("Hello PDF"), "{garbage_line}");

        if has_corpus {
            let corpus_line = line_for("alternate-color-space.pdf");
            let pages: usize = field(&corpus_line, "page_count")
                .parse()
                .expect("parse corpus page_count");
            assert!(pages >= 1, "{corpus_line}");
            let bytes: u64 = field(&corpus_line, "bytes")
                .parse()
                .expect("parse corpus bytes");
            assert!(bytes > 1_000_000, "corpus text layer lost: {corpus_line}");
        }

        let encrypted_line = line_for("encrypted.pdf");
        assert_eq!(
            field(&encrypted_line, "page_count"),
            "1",
            "{encrypted_line}"
        );
        assert!(encrypted_line.contains("Hello PDF"), "{encrypted_line}");

        let cycle_line = line_for("cycle.pdf");
        assert_eq!(field(&cycle_line, "page_count"), "1", "{cycle_line}");
        assert!(cycle_line.contains("Hello PDF"), "{cycle_line}");

        let broken_line = line_for("broken.pdf");
        assert_eq!(field(&broken_line, "page_count"), "0", "{broken_line}");
        assert!(
            broken_line.contains("[PDF could not be parsed:"),
            "{broken_line}"
        );

        let next_line = line_for("next.txt");
        assert_eq!(field(&next_line, "page_count"), "1", "{next_line}");
        assert!(next_line.contains("synthetic next document"), "{next_line}");
    }

    #[test]
    fn extract_pdf_text_returns_error_for_nonexistent_file() {
        let result = extract_pdf_text(Path::new("/nonexistent/path/test.pdf"));
        assert!(result.is_err());
    }

    use futures_core::Stream;
    use medical_core::error::{AppError, AppResult};
    use medical_core::types::ToolDef;
    use medical_core::types::ai::{
        CompletionRequest, CompletionResponse, ModelInfo, StreamChunk, ToolCompletionResponse,
    };
    use std::sync::Arc;

    /// A no-op provider for testing text-file paths (never actually called).
    struct NullProvider;
    #[async_trait::async_trait]
    impl AiProvider for NullProvider {
        fn name(&self) -> &str {
            "null"
        }
        async fn available_models(&self) -> AppResult<Vec<ModelInfo>> {
            Ok(vec![])
        }
        async fn complete(&self, _req: CompletionRequest) -> AppResult<CompletionResponse> {
            Err(AppError::Other("null provider".into()))
        }
        async fn complete_stream(
            &self,
            _req: CompletionRequest,
        ) -> AppResult<Box<dyn Stream<Item = AppResult<StreamChunk>> + Send + Unpin>> {
            Err(AppError::Other("null provider".into()))
        }
        async fn complete_with_tools(
            &self,
            _req: CompletionRequest,
            _tools: Vec<ToolDef>,
        ) -> AppResult<ToolCompletionResponse> {
            Err(AppError::Other("null provider".into()))
        }
    }

    #[tokio::test]
    async fn extract_text_txt_file_returns_content_directly() {
        // A text file should be read directly without any provider call.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "Patient has hypertension.").unwrap();

        // Pass a dummy provider — it should never be called for text files.
        let provider: Arc<dyn AiProvider> = Arc::new(NullProvider);
        let results = extract_text(&[path.to_string_lossy().to_string()], "glm-ocr", provider)
            .await
            .unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].filename, "notes.txt");
        assert!(results[0].text.contains("hypertension"));
        assert_eq!(results[0].page_count, 1);
    }

    #[test]
    fn pdfium_unavailable_message_is_descriptive() {
        // pdfium is fetched at runtime, so this message surfaces when the
        // download/load fails (offline, etc.). It must name pdfium and point at
        // the network recovery path — and still NOT ask the user to install
        // anything manually.
        assert!(PDFIUM_UNAVAILABLE_MSG.contains("pdfium"));
        let lower = PDFIUM_UNAVAILABLE_MSG.to_lowercase();
        assert!(
            lower.contains("download") || lower.contains("internet"),
            "should point at the download/network recovery"
        );
        assert!(
            !lower.contains("install"),
            "must not ask the user to install anything (pdfium is fetched automatically)"
        );
    }

    /// Validates the full runtime pdfium pipeline (download → extract →
    /// [macOS: ad-hoc sign] → bind → load → render → PNG encode) end-to-end.
    /// `#[ignore]` because it needs network to download pdfium on first run;
    /// run with `cargo test -p medical-processing --lib -- --ignored renders_pdf`.
    #[ignore = "requires network to download pdfium on first run"]
    #[tokio::test]
    async fn renders_pdf_when_pdfium_initialized() {
        // Use a temp data dir so the test downloads pdfium fresh (no pollution
        // of the real app data dir).
        let data_dir = tempfile::tempdir().unwrap();
        ensure_pdfium_initialized(data_dir.path())
            .await
            .expect("ensure should download + bind pdfium");

        // Build a minimal valid PDF (same fixture approach as
        // `extract_pdf_text_from_real_pdf`). pdfium renders text PDFs too, so
        // this exercises rasterization without needing a scanned/image PDF.
        use lopdf::content::{Content, Operation};
        use lopdf::{Dictionary, Document, Object, Stream, dictionary};

        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let content = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![100.into(), 700.into()]),
                Operation::new("Tj", vec![Object::string_literal("Scanned PDF OCR test")]),
                Operation::new("ET", vec![]),
            ],
        };
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id, "Contents" => content_id,
        });
        let pages = Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            ("Kids", Object::Array(vec![Object::Reference(page_id)])),
            ("Count", Object::Integer(1)),
            ("Resources", Object::Reference(resources_id)),
            (
                "MediaBox",
                Object::Array(vec![
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Integer(612),
                    Object::Integer(792),
                ]),
            ),
        ]);
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog", "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        doc.compress();

        let dir = tempfile::tempdir().unwrap();
        let pdf_path = dir.path().join("scan.pdf");
        doc.save(&pdf_path).unwrap();

        let rendered = render_pdf_pages(&pdf_path).expect("render should succeed");
        assert!(
            !rendered.pages.is_empty(),
            "should render at least one page"
        );
        assert_eq!(rendered.total_pages, 1, "fixture has one page");
        let (_, png) = &rendered.pages[0];
        assert!(
            png.len() > 100,
            "PNG bytes should be non-trivial, got {}",
            png.len()
        );
        assert_eq!(
            &png[..8],
            b"\x89PNG\r\n\x1a\n",
            "first page should be a PNG"
        );
    }

    /// Reasoning VLMs must opt out of chain-of-thought preambles on OCR
    /// requests so they don't burn OCR_MAX_TOKENS or hit the 120s timeout.
    #[test]
    fn build_image_ocr_request_disables_reasoning() {
        let req = build_image_ocr_request("data:image/png;base64,iVBOR=", "qwen3-vl");
        assert_eq!(
            req.reasoning_effort.as_deref(),
            Some(REASONING_EFFORT_DISABLE)
        );
        assert_eq!(req.reasoning_effort.as_deref(), Some("none"));
    }

    #[test]
    fn page_needs_ocr_classifies_sparse_vs_rich_pages() {
        assert!(page_needs_ocr(""), "empty scanned page needs OCR");
        assert!(
            page_needs_ocr("   \n\t  "),
            "whitespace-only page needs OCR"
        );
        assert!(
            page_needs_ocr("FAX FROM: VALLEY CLINIC  2026-01-15  PAGE 1/3"),
            "1-line fax header (<50 non-ws chars) needs OCR"
        );
        assert!(
            page_needs_ocr("CONFIDENTIAL - PRINTED FROM EHR"),
            "EHR watermark needs OCR"
        );
        assert!(
            page_needs_ocr(&"a".repeat(MIN_NATIVE_PDF_PAGE_CHARS - 1)),
            "49 non-ws chars still triggers OCR"
        );
        assert!(
            !page_needs_ocr(&"a".repeat(MIN_NATIVE_PDF_PAGE_CHARS)),
            "50 non-ws chars is treated as native digital text"
        );
        assert!(
            !page_needs_ocr(
                "Patient presents for annual follow-up of hypertension. BP 124/78 mmHg. Continue lisinopril 10 mg daily."
            ),
            "rich clinical page skips OCR"
        );
    }

    /// Mock vision provider that records every `CompletionRequest` and returns
    /// sequential OCR text responses.
    struct SequentialVisionProvider {
        responses: Mutex<std::collections::VecDeque<String>>,
        calls: Mutex<Vec<CompletionRequest>>,
    }

    impl SequentialVisionProvider {
        fn new(responses: impl IntoIterator<Item = impl Into<String>>) -> Self {
            Self {
                responses: Mutex::new(responses.into_iter().map(Into::into).collect()),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.lock().unwrap().len()
        }

        fn calls(&self) -> Vec<CompletionRequest> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl AiProvider for SequentialVisionProvider {
        fn name(&self) -> &str {
            "mock-vision"
        }
        async fn available_models(&self) -> AppResult<Vec<ModelInfo>> {
            Ok(vec![])
        }
        async fn complete(&self, req: CompletionRequest) -> AppResult<CompletionResponse> {
            self.calls.lock().unwrap().push(req);
            let content = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| "default ocr text".to_string());
            Ok(CompletionResponse {
                content,
                model: "mock-vision".to_string(),
                usage: medical_core::types::ai::UsageInfo::default(),
                tool_calls: vec![],
                finish_reason: None,
            })
        }
        async fn complete_stream(
            &self,
            _req: CompletionRequest,
        ) -> AppResult<Box<dyn Stream<Item = AppResult<StreamChunk>> + Send + Unpin>> {
            Err(AppError::Other("unused".into()))
        }
        async fn complete_with_tools(
            &self,
            _req: CompletionRequest,
            _tools: Vec<ToolDef>,
        ) -> AppResult<ToolCompletionResponse> {
            Err(AppError::Other("unused".into()))
        }
    }

    /// Build a valid multi-page PDF with `lopdf` where each entry in
    /// `page_texts` becomes one page (empty string => blank/scanned page with
    /// no text operators).
    fn write_multipage_text_pdf(path: &Path, page_texts: &[&str]) {
        use lopdf::content::{Content, Operation};
        use lopdf::{Dictionary, Document, Object, Stream, dictionary};

        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });

        let mut kids = Vec::with_capacity(page_texts.len());
        for text in page_texts {
            let ops = if text.is_empty() {
                vec![]
            } else {
                vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["F1".into(), 12.into()]),
                    Operation::new("Td", vec![72.into(), 720.into()]),
                    Operation::new("Tj", vec![Object::string_literal(*text)]),
                    Operation::new("ET", vec![]),
                ]
            };
            let content = Content { operations: ops };
            let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
            let page_id = doc.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "Contents" => content_id,
            });
            kids.push(Object::Reference(page_id));
        }

        let pages = Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            ("Kids", Object::Array(kids)),
            ("Count", Object::Integer(page_texts.len() as i64)),
            ("Resources", Object::Reference(resources_id)),
            (
                "MediaBox",
                Object::Array(vec![
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Integer(612),
                    Object::Integer(792),
                ]),
            ),
        ]);
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        doc.compress();
        doc.save(path).unwrap();
    }

    fn tiny_png_bytes() -> Vec<u8> {
        let img = image::RgbImage::from_pixel(2, 2, image::Rgb([255, 255, 255]));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .expect("encode tiny png");
        out
    }

    #[tokio::test]
    async fn extract_text_multipage_tiff_ocrs_all_frames_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fax.tiff");
        let raw = tiff_pages::tests::build_synthetic_multipage_rgb_tiff(3);
        std::fs::write(&path, raw).unwrap();

        let mock = Arc::new(SequentialVisionProvider::new([
            "Fax page 1: Patient referral",
            "Fax page 2: Lab panel results",
            "Fax page 3: Medication list",
        ]));
        let provider: Arc<dyn AiProvider> = mock.clone();

        let results = extract_text(&[path.to_string_lossy().into_owned()], "qwen3-vl", provider)
            .await
            .expect("extract 3-frame TIFF");

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].filename, "fax.tiff");
        assert_eq!(results[0].page_count, 3);
        assert_eq!(mock.call_count(), 3);
        for req in mock.calls() {
            assert_eq!(
                req.reasoning_effort.as_deref(),
                Some(REASONING_EFFORT_DISABLE)
            );
        }
        let text = &results[0].text;
        let p1 = text
            .find("--- Page 1 ---\nFax page 1: Patient referral")
            .expect("page 1");
        let p2 = text
            .find("--- Page 2 ---\nFax page 2: Lab panel results")
            .expect("page 2");
        let p3 = text
            .find("--- Page 3 ---\nFax page 3: Medication list")
            .expect("page 3");
        assert!(p1 < p2 && p2 < p3, "frames must stay in page order");
        assert!(
            !text.contains("[Truncated:"),
            "3-page TIFF must not be truncated"
        );
    }

    #[tokio::test]
    async fn extract_text_multipage_tiff_enforces_page_cap_and_truncation_notice() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long-fax.tif");
        let total = MAX_PDF_OCR_PAGES + 2; // 52 frames
        let raw = tiff_pages::tests::build_synthetic_multipage_rgb_tiff(total);
        std::fs::write(&path, raw).unwrap();

        let mock = Arc::new(SequentialVisionProvider::new(
            (1..=total).map(|i| format!("Fax body {i}")),
        ));
        let provider: Arc<dyn AiProvider> = mock.clone();

        let results = extract_text(&[path.to_string_lossy().into_owned()], "glm-ocr", provider)
            .await
            .expect("extract capped multi-page TIFF");

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].page_count, MAX_PDF_OCR_PAGES);
        assert_eq!(mock.call_count(), MAX_PDF_OCR_PAGES);
        assert!(
            results[0].text.contains(&format!(
                "[Truncated: only the first {MAX_PDF_OCR_PAGES} of {total} pages were OCR'd.]"
            )),
            "expected truncation notice, got: {}",
            results[0].text
        );
    }

    #[tokio::test]
    async fn extract_text_single_frame_tiff_preserves_single_image_format() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("single.tiff");
        let raw = tiff_pages::tests::build_synthetic_multipage_rgb_tiff(1);
        std::fs::write(&path, raw).unwrap();

        let mock = Arc::new(SequentialVisionProvider::new(["Single scan text"]));
        let provider: Arc<dyn AiProvider> = mock.clone();

        let results = extract_text(&[path.to_string_lossy().into_owned()], "glm-ocr", provider)
            .await
            .expect("extract 1-frame TIFF");

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].page_count, 1);
        assert_eq!(results[0].text, "Single scan text");
        assert_eq!(mock.call_count(), 1);
    }

    #[tokio::test]
    async fn hybrid_pdf_native_text_rich_skips_pdfium_and_vision() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("digital-consult.pdf");
        write_multipage_text_pdf(
            &path,
            &[
                "Cardiology consultation note: Patient presents with exertional dyspnea for three weeks. ECG shows normal sinus rhythm.",
                "Assessment and plan: Order transthoracic echocardiogram and BNP. Continue metoprolol succinate 50 mg once daily.",
            ],
        );

        let provider: Arc<dyn AiProvider> = Arc::new(NullProvider);
        let result = process_pdf_file(
            &path,
            "digital-consult.pdf".to_string(),
            "pdf",
            "unused",
            &provider,
            MAX_PDF_OCR_PAGES,
            |_, _, _| panic!("pdfium must not be invoked for text-rich native PDFs"),
        )
        .await;

        assert_eq!(result.page_count, 2);
        let p1 = result
            .text
            .find("Cardiology consultation note")
            .expect("page 1");
        let p2 = result.text.find("Assessment and plan").expect("page 2");
        assert!(p1 < p2, "native pages must stay in order");
    }

    #[tokio::test]
    async fn hybrid_pdf_fax_header_triggers_ocr() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("faxed-lab.pdf");
        // Only a 1-line fax stamp in the PDF text layer (<50 non-ws chars).
        write_multipage_text_pdf(&path, &["FAX FROM: VALLEY LABS  2026-01-15  P1/1"]);

        let mock = Arc::new(SequentialVisionProvider::new([
            "HbA1c: 7.4% (Ref <5.7%)\nCreatinine: 88 umol/L",
        ]));
        let provider: Arc<dyn AiProvider> = mock.clone();
        let requested_pages = Arc::new(Mutex::new(Vec::<usize>::new()));
        let requested_clone = requested_pages.clone();

        let result = process_pdf_file(
            &path,
            "faxed-lab.pdf".to_string(),
            "pdf",
            "glm-ocr",
            &provider,
            MAX_PDF_OCR_PAGES,
            move |_, targets, _| {
                let pages = targets
                    .expect("should pass explicit sparse page list")
                    .to_vec();
                *requested_clone.lock().unwrap() = pages.clone();
                Ok(RenderedPdfPages {
                    pages: pages.into_iter().map(|p| (p, tiny_png_bytes())).collect(),
                    total_pages: 1,
                })
            },
        )
        .await;

        assert_eq!(*requested_pages.lock().unwrap(), vec![1]);
        assert_eq!(mock.call_count(), 1);
        assert_eq!(result.page_count, 1);
        assert!(result.text.contains("HbA1c: 7.4%"));
        assert!(result.text.contains("Creatinine: 88 umol/L"));
    }

    #[tokio::test]
    async fn hybrid_pdf_mixed_digital_and_scanned_combines_in_page_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hybrid-chart.pdf");
        write_multipage_text_pdf(
            &path,
            &[
                "Page one digital cover note: Referring physician requests urgent endocrine assessment for worsening glycemic control.",
                "",                                  // Pure scanned page (no text ops)
                "FAX STAMP: CLINIC 2026-02-01 P3/4", // Sparse fax header
                "Page four digital medication reconciliation: Metformin 1000 mg BID, Empagliflozin 10 mg daily, Atorvastatin 20 mg QHS.",
            ],
        );

        let mock = Arc::new(SequentialVisionProvider::new([
            "Scanned ECG report: Sinus rhythm, rate 72 bpm.",
            "Scanned lab table: Fasting glucose 9.2 mmol/L.",
        ]));
        let provider: Arc<dyn AiProvider> = mock.clone();
        let requested_pages = Arc::new(Mutex::new(Vec::<usize>::new()));
        let requested_clone = requested_pages.clone();

        let result = process_pdf_file(
            &path,
            "hybrid-chart.pdf".to_string(),
            "pdf",
            "glm-ocr",
            &provider,
            MAX_PDF_OCR_PAGES,
            move |_, targets, _| {
                let pages = targets.expect("should pass sparse page targets").to_vec();
                *requested_clone.lock().unwrap() = pages.clone();
                Ok(RenderedPdfPages {
                    pages: pages.into_iter().map(|p| (p, tiny_png_bytes())).collect(),
                    total_pages: 4,
                })
            },
        )
        .await;

        // Only sparse pages 2 and 3 must be rasterized and sent to the vision model.
        assert_eq!(*requested_pages.lock().unwrap(), vec![2, 3]);
        assert_eq!(mock.call_count(), 2);
        assert_eq!(result.page_count, 4);

        let text = &result.text;
        let idx1 = text
            .find("--- Page 1 ---\nPage one digital cover note")
            .expect("page 1 native");
        let idx2 = text
            .find("--- Page 2 ---\nScanned ECG report")
            .expect("page 2 OCR");
        let idx3 = text
            .find("--- Page 3 ---\nScanned lab table")
            .expect("page 3 OCR");
        let idx4 = text
            .find("--- Page 4 ---\nPage four digital medication reconciliation")
            .expect("page 4 native");
        assert!(
            idx1 < idx2 && idx2 < idx3 && idx3 < idx4,
            "mixed native + OCR pages must preserve page order: {text}"
        );
    }

    #[tokio::test]
    async fn hybrid_pdf_enforces_max_ocr_pages_and_truncation_notice() {
        let dir = tempfile::tempdir().unwrap();
        let scanned_path = dir.path().join("all-scanned.pdf");
        write_multipage_text_pdf(&scanned_path, &["FAX 1/4", "FAX 2/4", "FAX 3/4", "FAX 4/4"]);

        let mock = Arc::new(SequentialVisionProvider::new(["OCR p1", "OCR p2"]));
        let provider: Arc<dyn AiProvider> = mock.clone();
        let result = process_pdf_file(
            &scanned_path,
            "all-scanned.pdf".to_string(),
            "pdf",
            "glm-ocr",
            &provider,
            2,
            |_, targets, cap| {
                let pages: Vec<usize> = targets.unwrap().iter().copied().take(cap).collect();
                assert_eq!(pages, vec![1, 2]);
                Ok(RenderedPdfPages {
                    pages: pages.into_iter().map(|p| (p, tiny_png_bytes())).collect(),
                    total_pages: 4,
                })
            },
        )
        .await;

        assert_eq!(result.page_count, 2);
        assert_eq!(mock.call_count(), 2);
        assert!(
            result
                .text
                .contains("[Truncated: only the first 2 of 4 pages were OCR'd.]"),
            "got: {}",
            result.text
        );

        // Now test a 5-page mixed PDF (2 native + 3 scanned) with max_ocr_pages = 2:
        // both native pages must remain, only the first 2 scanned pages OCR'd.
        let mixed_path = dir.path().join("mixed-capped.pdf");
        write_multipage_text_pdf(
            &mixed_path,
            &[
                "Native page one has plenty of digital clinical text to exceed the fifty character threshold easily.",
                "FAX 2/5",
                "FAX 3/5",
                "FAX 4/5",
                "Native page five also has plenty of digital clinical text to exceed the fifty character threshold.",
            ],
        );

        let mock2 = Arc::new(SequentialVisionProvider::new(["OCR scan 2", "OCR scan 3"]));
        let provider2: Arc<dyn AiProvider> = mock2.clone();
        let result2 = process_pdf_file(
            &mixed_path,
            "mixed-capped.pdf".to_string(),
            "pdf",
            "glm-ocr",
            &provider2,
            2,
            |_, targets, cap| {
                let pages: Vec<usize> = targets.unwrap().iter().copied().take(cap).collect();
                assert_eq!(pages, vec![2, 3]);
                Ok(RenderedPdfPages {
                    pages: pages.into_iter().map(|p| (p, tiny_png_bytes())).collect(),
                    total_pages: 5,
                })
            },
        )
        .await;

        assert_eq!(result2.page_count, 4);
        assert_eq!(mock2.call_count(), 2);
        assert!(result2.text.contains("Native page one"));
        assert!(result2.text.contains("OCR scan 2"));
        assert!(result2.text.contains("OCR scan 3"));
        assert!(result2.text.contains("Native page five"));
        assert!(
            result2
                .text
                .contains("[Truncated: only the first 2 of 3 scanned pages were OCR'd.]"),
            "got: {}",
            result2.text
        );
    }

    #[tokio::test]
    async fn hybrid_pdf_when_pdfium_unavailable_preserves_native_and_flags_blank_pages() {
        let dir = tempfile::tempdir().unwrap();
        let mixed_path = dir.path().join("mixed-offline.pdf");
        write_multipage_text_pdf(
            &mixed_path,
            &[
                "Native page one has rich digital text that should not be lost even when pdfium is unavailable.",
                "",
            ],
        );

        let provider: Arc<dyn AiProvider> = Arc::new(NullProvider);
        let result = process_pdf_file(
            &mixed_path,
            "mixed-offline.pdf".to_string(),
            "pdf",
            "unused",
            &provider,
            MAX_PDF_OCR_PAGES,
            |_, _, _| Err(PDFIUM_UNAVAILABLE_MSG.to_string()),
        )
        .await;

        assert_eq!(result.page_count, 1);
        assert!(
            result
                .text
                .contains("Native page one has rich digital text")
        );
        assert!(result.text.contains(PDFIUM_UNAVAILABLE_MSG));

        // Purely blank scanned PDF still returns PDFIUM_UNAVAILABLE_MSG with page_count = 0.
        let blank_path = dir.path().join("blank-offline.pdf");
        write_multipage_text_pdf(&blank_path, &[""]);
        let blank_res = process_pdf_file(
            &blank_path,
            "blank-offline.pdf".to_string(),
            "pdf",
            "unused",
            &provider,
            MAX_PDF_OCR_PAGES,
            |_, _, _| Err(PDFIUM_UNAVAILABLE_MSG.to_string()),
        )
        .await;
        assert_eq!(blank_res.page_count, 0);
        assert_eq!(blank_res.text, PDFIUM_UNAVAILABLE_MSG);
    }

    /// Regression (#87.3): when page `k` fails native extraction (where
    /// `pdf_extract::extract_text_by_pages` stops early and drops pages `k..=N`),
    /// `process_pdf_file` must still detect the real page count, keep native text
    /// on extractable pages, and route unextractable pages through pdfium OCR
    /// (respecting `max_ocr_pages` + truncation notice).
    #[tokio::test]
    async fn hybrid_pdf_routes_unextractable_page_to_pdfium_instead_of_dropping_trailing_pages() {
        use lopdf::content::{Content, Operation};
        use lopdf::{Dictionary, Document, Object, Stream, dictionary};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("early-stop.pdf");

        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let media_box = Object::Array(vec![
            Object::Integer(0),
            Object::Integer(0),
            Object::Integer(612),
            Object::Integer(792),
        ]);

        // Page 1: rich native digital text with its own MediaBox.
        let p1_content = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![72.into(), 720.into()]),
                Operation::new(
                    "Tj",
                    vec![Object::string_literal(
                        "Page one digital consult note with sufficient clinical text to pass the native threshold.",
                    )],
                ),
                Operation::new("ET", vec![]),
            ],
        };
        let p1_stream = doc.add_object(Stream::new(dictionary! {}, p1_content.encode().unwrap()));
        let p1_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => media_box.clone(),
            "Resources" => resources_id,
            "Contents" => p1_stream,
        });

        // Page 2: missing MediaBox (no inherited MediaBox on Pages node either)
        // so `pdf_extract::output_doc_page` fails/panics on page 2 — exactly the
        // early-stop trigger where `pdf_extract::extract_text_by_pages` used to
        // stop at page 1 and silently drop pages 2 and 3.
        let p2_stream = doc.add_object(Stream::new(dictionary! {}, vec![]));
        let p2_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => p2_stream,
        });

        // Page 3: also missing MediaBox (trailing unextractable page).
        let p3_stream = doc.add_object(Stream::new(dictionary! {}, vec![]));
        let p3_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => p3_stream,
        });

        let pages = Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            (
                "Kids",
                Object::Array(vec![
                    Object::Reference(p1_id),
                    Object::Reference(p2_id),
                    Object::Reference(p3_id),
                ]),
            ),
            ("Count", Object::Integer(3)),
        ]);
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        doc.save(&path).unwrap();

        // Full OCR of both unextractable trailing pages 2 and 3.
        let mock = Arc::new(SequentialVisionProvider::new([
            "OCR recovered page 2 labs",
            "OCR recovered page 3 meds",
        ]));
        let provider: Arc<dyn AiProvider> = mock.clone();
        let requested = Arc::new(Mutex::new(Vec::<usize>::new()));
        let requested_clone = requested.clone();

        let result = process_pdf_file(
            &path,
            "early-stop.pdf".to_string(),
            "pdf",
            "glm-ocr",
            &provider,
            MAX_PDF_OCR_PAGES,
            move |_, targets, _| {
                let pages = targets.expect("targets").to_vec();
                *requested_clone.lock().unwrap() = pages.clone();
                Ok(RenderedPdfPages {
                    pages: pages.into_iter().map(|p| (p, tiny_png_bytes())).collect(),
                    total_pages: 3,
                })
            },
        )
        .await;

        assert_eq!(*requested.lock().unwrap(), vec![2, 3]);
        assert_eq!(mock.call_count(), 2);
        assert_eq!(result.page_count, 3);
        assert!(result.text.contains("Page one digital consult note"));
        assert!(
            result
                .text
                .contains("--- Page 2 ---\nOCR recovered page 2 labs")
        );
        assert!(
            result
                .text
                .contains("--- Page 3 ---\nOCR recovered page 3 meds")
        );

        // With `max_ocr_pages = 1`, page 2 is OCR'd and page 3 triggers truncation notice.
        let mock_cap = Arc::new(SequentialVisionProvider::new(["OCR recovered page 2 labs"]));
        let provider_cap: Arc<dyn AiProvider> = mock_cap.clone();
        let capped = process_pdf_file(
            &path,
            "early-stop.pdf".to_string(),
            "pdf",
            "glm-ocr",
            &provider_cap,
            1,
            |_, targets, cap| {
                let pages: Vec<usize> = targets.unwrap().iter().copied().take(cap).collect();
                assert_eq!(pages, vec![2]);
                Ok(RenderedPdfPages {
                    pages: pages.into_iter().map(|p| (p, tiny_png_bytes())).collect(),
                    total_pages: 3,
                })
            },
        )
        .await;

        assert_eq!(capped.page_count, 2);
        assert!(capped.text.contains("Page one digital consult note"));
        assert!(capped.text.contains("OCR recovered page 2 labs"));
        assert!(
            capped
                .text
                .contains("[Truncated: only the first 1 of 2 scanned pages were OCR'd.]"),
            "expected truncation notice, got: {}",
            capped.text
        );
    }

    /// Regression (#87.4): when pdfium is unavailable on fax-stamped PDFs where
    /// `page_needs_ocr(native_text)` is true (even though `!native_text.is_empty()`),
    /// both 1-page and multi-page PDFs must append `PDFIUM_UNAVAILABLE_MSG` for
    /// every sparse page instead of silently returning only fax headers.
    #[tokio::test]
    async fn fax_stamped_pdf_when_pdfium_unavailable_flags_every_sparse_page() {
        let dir = tempfile::tempdir().unwrap();
        let provider: Arc<dyn AiProvider> = Arc::new(NullProvider);

        // 1-page fax-stamped PDF
        let one_page = dir.path().join("fax-1p.pdf");
        write_multipage_text_pdf(&one_page, &["FAX FROM LAB P.1"]);
        let res1 = process_pdf_file(
            &one_page,
            "fax-1p.pdf".to_string(),
            "pdf",
            "unused",
            &provider,
            MAX_PDF_OCR_PAGES,
            |_, _, _| Err(PDFIUM_UNAVAILABLE_MSG.to_string()),
        )
        .await;
        assert_eq!(res1.page_count, 1);
        assert!(res1.text.contains("FAX FROM LAB P.1"), "got: {}", res1.text);
        assert!(
            res1.text.contains(PDFIUM_UNAVAILABLE_MSG),
            "1-page fax-stamped PDF must surface pdfium unavailable notice: {}",
            res1.text
        );

        // Multi-page PDF with 1 rich page + 2 fax-stamped pages
        let multi = dir.path().join("fax-3p.pdf");
        write_multipage_text_pdf(
            &multi,
            &[
                "Rich digital referral summary with full clinical history exceeding fifty non-whitespace characters.",
                "FAX FROM LAB P.2",
                "FAX FROM LAB P.3",
            ],
        );
        let res3 = process_pdf_file(
            &multi,
            "fax-3p.pdf".to_string(),
            "pdf",
            "unused",
            &provider,
            MAX_PDF_OCR_PAGES,
            |_, _, _| Err(PDFIUM_UNAVAILABLE_MSG.to_string()),
        )
        .await;
        assert_eq!(res3.page_count, 3);
        assert!(res3.text.contains("Rich digital referral summary"));
        assert!(
            res3.text.contains(&format!(
                "--- Page 2 ---\nFAX FROM LAB P.2\n{PDFIUM_UNAVAILABLE_MSG}"
            )),
            "page 2 fax stamp must preserve header + append notice: {}",
            res3.text
        );
        assert!(
            res3.text.contains(&format!(
                "--- Page 3 ---\nFAX FROM LAB P.3\n{PDFIUM_UNAVAILABLE_MSG}"
            )),
            "page 3 fax stamp must preserve header + append notice: {}",
            res3.text
        );
        // Rich page 1 must NOT carry the pdfium error notice.
        let p1_block = res3
            .text
            .split("--- Page 2 ---")
            .next()
            .expect("page 1 block");
        assert!(
            !p1_block.contains(PDFIUM_UNAVAILABLE_MSG),
            "rich native page 1 must not be flagged: {p1_block}"
        );
    }

    /// Regression (#87.9): when a requested non-truncated page is absent from
    /// pdfium's `rendered_map` (e.g. pdfium returned fewer pages than
    /// `native_pages.len()`), `process_pdf_file` must emit a page-level fallback
    /// notice preserving any `native_text` instead of silently dropping the page.
    #[tokio::test]
    async fn missing_rendered_page_emits_fallback_notice_preserving_native_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("short-render.pdf");
        write_multipage_text_pdf(
            &path,
            &[
                "Rich native cover page with more than fifty non-whitespace characters of clinical text.",
                "FAX STAMP P.2",
                "",
            ],
        );

        let mock = Arc::new(SequentialVisionProvider::new(["OCR page 2 body"]));
        let provider: Arc<dyn AiProvider> = mock.clone();
        let result = process_pdf_file(
            &path,
            "short-render.pdf".to_string(),
            "pdf",
            "glm-ocr",
            &provider,
            MAX_PDF_OCR_PAGES,
            // Simulate pdfium returning only page 2 out of requested [2, 3]
            // (and also omit page 2 in a second check below).
            |_, targets, _| {
                assert_eq!(targets, Some(&[2, 3][..]));
                Ok(RenderedPdfPages {
                    pages: vec![(2, tiny_png_bytes())],
                    total_pages: 2,
                })
            },
        )
        .await;

        assert_eq!(result.page_count, 3);
        assert!(result.text.contains("Rich native cover page"));
        assert!(result.text.contains("--- Page 2 ---\nOCR page 2 body"));
        assert!(
            result
                .text
                .contains("--- Page 3 ---\n[Page could not be rendered for OCR.]"),
            "missing blank page 3 must emit fallback notice: {}",
            result.text
        );

        // When the missing page has short native text (fax stamp), preserve it!
        let mock2 = Arc::new(SequentialVisionProvider::new(Vec::<String>::new()));
        let provider2: Arc<dyn AiProvider> = mock2.clone();
        let result2 = process_pdf_file(
            &path,
            "short-render.pdf".to_string(),
            "pdf",
            "glm-ocr",
            &provider2,
            MAX_PDF_OCR_PAGES,
            |_, _, _| {
                Ok(RenderedPdfPages {
                    pages: vec![],
                    total_pages: 1,
                })
            },
        )
        .await;

        assert_eq!(result2.page_count, 3);
        assert!(
            result2
                .text
                .contains("--- Page 2 ---\nFAX STAMP P.2\n[Page could not be rendered for OCR.]"),
            "missing fax-stamped page 2 must preserve native text + emit notice: {}",
            result2.text
        );
    }
}
