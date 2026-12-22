//! Document OCR pipeline: extract text from files (text, images, PDFs).
//!
//! Text files are read directly. Images are sent to a vision model. PDFs with
//! an embedded text layer are extracted via `pdf-extract`; scanned (image-only)
//! PDFs are rendered to page images by the bundled pdfium library and OCR'd
//! page-by-page through the vision model. No external tools or installs are
//! required — pdfium ships inside the app as a Tauri resource.
//!
//! **HIPAA note:** Extracted content is never logged — only filenames and
//! page/character counts appear in tracing. Rendered page images live only in
//! RAM (never written to disk).

use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

pub mod clean;

pub use clean::clean_ocr_text;

use medical_core::traits::ai_provider::AiProvider;
use medical_core::types::ai::{
    CompletionRequest, ContentPart, ImageUrlData, Message, MessageContent, Role,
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
        reasoning_effort: None,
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

/// Maximum number of pages to rasterize + OCR per scanned PDF. Bounds work and
/// temp-disk usage for very large documents.
const MAX_PDF_OCR_PAGES: usize = 50;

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

/// Ensure the pdfium library is present and integrity-verified in
/// `{data_dir}/pdfium/` (`0700` on Unix), downloading + extracting it (and
/// ad-hoc signing on macOS) if missing, stale, or tampered. Returns the
/// directory containing the verified lib. Fails closed immediately if the
/// cache directory itself is a symlink.
pub async fn ensure_pdfium_available(data_dir: &Path) -> Result<std::path::PathBuf, String> {
    let pdfium_dir = data_dir.join("pdfium");
    if let Ok(meta) = std::fs::symlink_metadata(&pdfium_dir)
        && (meta.file_type().is_symlink() || !meta.is_dir())
    {
        return Err("refusing symlinked or non-directory pdfium cache".into());
    }

    // Fast path before taking the lock (uncontended once cached and verified).
    if let Some(dir) = cached_pdfium_dir(data_dir) {
        ensure_private_pdfium_dir(&dir).map_err(|e| format!("tighten pdfium dir: {e}"))?;
        return Ok(dir);
    }
    let _guard = PDFIUM_ENSURE_LOCK.lock().await;
    // Re-check after acquiring: another task may have completed the download
    // while we waited.
    if let Some(dir) = cached_pdfium_dir(data_dir) {
        ensure_private_pdfium_dir(&dir).map_err(|e| format!("tighten pdfium dir: {e}"))?;
        return Ok(dir);
    }

    // Create/verify the private 0700 cache dir before hitting the network so
    // a symlinked cache dir fails closed without downloading anything.
    ensure_private_pdfium_dir(&pdfium_dir).map_err(|e| format!("create pdfium dir: {e}"))?;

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
    let bin_path = tokio::task::spawn_blocking(move || -> Result<std::path::PathBuf, String> {
        install_pdfium_from_tgz_bytes(&pdfium_dir, &bytes, asset, member, lib_name, expected, true)
    })
    .await
    .map_err(|e| format!("pdfium extract task failed: {e}"))??;
    tracing::info!(path = %bin_path.display(), "pdfium ready");
    Ok(bin_path)
}

/// The pdfium dir, if the cache directory, stamps, and library all pass
/// non-symlink + SHA-256 integrity verification for [`PDFIUM_BIN_VERSION`].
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
    let lib_dir = ensure_pdfium_available(data_dir).await?;
    if let Err(e) = init_pdfium(&lib_dir) {
        // A cached lib that fails to verify or bind would otherwise fail
        // forever. Clear the stamps so the next call re-fetches a fresh copy.
        let _ = std::fs::remove_file(lib_dir.join(PDFIUM_VERSION_FILE));
        let _ = std::fs::remove_file(lib_dir.join(PDFIUM_INTEGRITY_FILE));
        Err(e)
    } else {
        Ok(())
    }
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
        .status();
    let status = std::process::Command::new("codesign")
        .args(["--force", "--options", "runtime", "--sign", "-"])
        .arg(lib)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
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

/// Bind pdfium from a directory containing the verified platform library.
/// Idempotent. Enforces non-symlink + SHA-256 verification before `dlopen`.
/// Usually called by [`ensure_pdfium_initialized`]; exposed for tests that want
/// to bind against a pre-placed lib.
pub fn init_pdfium(lib_dir: &Path) -> Result<(), String> {
    if PDFIUM.get().is_some() {
        return Ok(());
    }
    let verified_lib_path = verify_pdfium_dir(lib_dir)?;
    let lib_path = Pdfium::pdfium_platform_library_name_at_path(lib_dir);
    if lib_path != verified_lib_path {
        return Err("pdfium library path mismatch against verified binary".into());
    }
    let bindings = Pdfium::bind_to_library(lib_path)
        .map_err(|e| format!("pdfium bind_to_library({:?}): {e}", lib_dir))?;
    let _ = PDFIUM.set(Mutex::new(Pdfium::new(bindings)));
    Ok(())
}

/// Render up to [`MAX_PDF_OCR_PAGES`] pages of `pdf_path` to in-memory PNG
/// bytes at [`PDF_OCR_DPI`], via the bundled pdfium. Returns
/// `((page_number, png_bytes) in page order, total page count)` — the total
/// lets the caller surface truncation instead of silently dropping pages
/// past the cap. PHI never touches disk — rendered pages live only in RAM.
/// Synchronous (CPU + FFI work); callers should run it on a
/// `spawn_blocking` thread. Returns `Err(PDFIUM_UNAVAILABLE_MSG.to_string())`
/// if pdfium wasn't initialized, or `Err(<reason>)` on load/render failure.
/// The pages a scanned PDF rendered to PNG, plus the document's TOTAL page
/// count (the total lets the caller surface truncation past
/// [`MAX_PDF_OCR_PAGES`] instead of silently dropping pages).
struct RenderedPdfPages {
    pages: Vec<(usize, Vec<u8>)>,
    total_pages: usize,
}

fn render_pdf_pages(pdf_path: &Path) -> Result<RenderedPdfPages, String> {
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
    let mut pages: Vec<(usize, Vec<u8>)> = Vec::new();
    for (i, page) in document.pages().iter().enumerate() {
        if i >= MAX_PDF_OCR_PAGES {
            break;
        }
        // Render at a pixel width matching PDF_OCR_DPI for this page's width.
        let target_w = ((page.width().value * scale).round() as i32).max(1);
        let config = PdfRenderConfig::new().set_target_width(target_w);
        let img = page
            .render_with_config(&config)
            .map_err(|e| format!("pdfium render page {}: {e}", i + 1))?
            .as_image()
            .map_err(|e| format!("pdfium as_image page {}: {e}", i + 1))?;
        let mut png = Vec::new();
        img.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .map_err(|e| format!("png encode page {}: {e}", i + 1))?;
        pages.push((i + 1, png));
    }
    Ok(RenderedPdfPages { pages, total_pages })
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
                let path_buf = path.to_path_buf();
                match tokio::task::spawn_blocking(move || {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        pdf_extract::extract_text(&path_buf)
                    }))
                })
                .await
                {
                    Ok(Ok(Ok(text))) => {
                        let text = text.trim().to_string();
                        if text.is_empty() {
                            // Scanned PDF (no text layer): render pages to PNG
                            // via the bundled pdfium and OCR each through the
                            // vision model.
                            tracing::info!(file_ext = %file_ext, "OCR: PDF text empty — trying pdfium rasterization");
                            let path_buf = path.to_path_buf();
                            let render_res =
                                tokio::task::spawn_blocking(move || render_pdf_pages(&path_buf))
                                    .await;
                            match render_res {
                                Ok(Ok(rendered)) => {
                                    let RenderedPdfPages {
                                        pages: rendered_pages,
                                        total_pages,
                                    } = rendered;
                                    let page_count = rendered_pages.len();
                                    let mut pages: Vec<String> = Vec::with_capacity(page_count);
                                    for (page_num, png_bytes) in rendered_pages {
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
                                                    "OCR: page failed"
                                                );
                                                format!("[Page OCR failed: {e}]")
                                            }
                                        };
                                        pages.push(format!(
                                            "--- Page {} ---\n{}",
                                            page_num, page_text
                                        ));
                                    }
                                    // Pages past the cap were never rendered —
                                    // say so instead of silently dropping them.
                                    if total_pages > page_count {
                                        pages.push(format!(
                                            "[Truncated: only the first {page_count} of \
                                             {total_pages} pages were OCR'd.]"
                                        ));
                                    }
                                    let text = pages.join("\n\n");
                                    tracing::info!(file_ext = %file_ext, pages = page_count, chars = text.len(), "OCR: scanned PDF OCR'd via pdfium");
                                    results.push(OcrPageResult {
                                        filename,
                                        text,
                                        page_count,
                                    });
                                }
                                Ok(Err(msg)) => {
                                    tracing::warn!(file_ext = %file_ext, reason = %msg, "OCR: pdfium rasterization failed");
                                    results.push(OcrPageResult {
                                        filename,
                                        text: msg,
                                        page_count: 0,
                                    });
                                }
                                Err(e) => {
                                    tracing::warn!(file_ext = %file_ext, error = %e, "OCR: pdfium render task failed");
                                    results.push(OcrPageResult {
                                        filename,
                                        text: format!("[PDF rendering task failed: {e}]"),
                                        page_count: 0,
                                    });
                                }
                            }
                        } else {
                            tracing::info!(file_ext = %file_ext, chars = text.len(), "OCR: PDF text extracted");
                            results.push(OcrPageResult {
                                filename,
                                text,
                                page_count: 1,
                            });
                        }
                    }
                    Ok(Ok(Err(e))) => {
                        let err_str = e.to_string();
                        let msg = if err_str.to_lowercase().contains("password")
                            || err_str.to_lowercase().contains("encrypt")
                        {
                            "[This PDF is password-protected. Remove the password and retry.]"
                                .to_string()
                        } else {
                            format!("[PDF could not be parsed: {err_str}]")
                        };
                        tracing::warn!(file_ext = %file_ext, error = %err_str, "OCR: PDF extraction failed");
                        results.push(OcrPageResult {
                            filename,
                            text: msg,
                            page_count: 0,
                        });
                        continue;
                    }
                    Ok(Err(_)) => {
                        tracing::warn!(file_ext = %file_ext, "OCR: PDF parser panicked (corrupt file)");
                        results.push(OcrPageResult {
                            filename,
                            text: "[PDF appears to be corrupt or malformed.]".to_string(),
                            page_count: 0,
                        });
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(file_ext = %file_ext, error = %e, "OCR: PDF task failed");
                        results.push(OcrPageResult {
                            filename,
                            text: format!("[PDF processing failed unexpectedly: {e}]"),
                            page_count: 0,
                        });
                        continue;
                    }
                }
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
                let ext_for_url = if ext_str == "tiff" || ext_str == "tif" {
                    "png"
                } else {
                    ext_str.as_str()
                };
                let ext_for_capture = ext_str.clone();
                let image_data = match tokio::task::spawn_blocking(move || {
                    let raw =
                        std::fs::read(&path_buf).map_err(|e| OcrError::ReadError(e.to_string()))?;
                    // Convert TIFF to PNG — vision models don't accept TIFF directly.
                    if ext_for_capture == "tiff" || ext_for_capture == "tif" {
                        let img =
                            image::load_from_memory_with_format(&raw, image::ImageFormat::Tiff)
                                .map_err(|e| OcrError::ReadError(format!("TIFF decode: {e}")))?;
                        let mut png_bytes = Vec::new();
                        img.write_to(
                            &mut std::io::Cursor::new(&mut png_bytes),
                            image::ImageFormat::Png,
                        )
                        .map_err(|e| OcrError::ReadError(format!("PNG encode: {e}")))?;
                        Ok::<Vec<u8>, OcrError>(png_bytes)
                    } else {
                        Ok(raw)
                    }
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
            assert_eq!(field(&corpus_line, "page_count"), "1", "{corpus_line}");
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
}
