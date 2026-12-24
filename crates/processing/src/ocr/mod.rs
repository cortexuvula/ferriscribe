//! Document OCR pipeline: extract text from files (text, images, PDFs, Office docs).
//!
//! Text files are read directly. Images are validated (header/dimensions) and
//! sent to a local vision model (multi-page TIFF faxes are decoded lazily
//! frame-by-frame into PNGs). PDFs are inspected per-page via `pdf-extract`:
//! text-rich digital pages keep their fast native text without loading pdfium,
//! while sparse/scanned pages (e.g. blank scans, 1-line fax headers, or EHR
//! watermarks) are rendered lazily page-by-page by a runtime-fetched,
//! SHA-256-verified pdfium library and OCR'd through the vision model in page
//! order.
//!
//! **HIPAA note:** Logs record only static file-type labels, static error
//! categories, and page/character/byte counts — never patient filenames, file
//! paths, extracted content, or raw parser error strings. Rendered page images
//! live strictly in RAM (never written to disk).

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub mod clean;
mod office;
mod pdf;
mod pdfium;
mod tiff_pages;

pub use clean::clean_ocr_text;
pub use pdfium::{ensure_pdfium_available, ensure_pdfium_initialized, init_pdfium};

use medical_core::error::AppError;
use medical_core::traits::ai_provider::AiProvider;
use medical_core::types::ai::{
    CompletionRequest, ContentPart, ImageUrlData, Message, MessageContent,
    REASONING_EFFORT_DISABLE, Role,
};
use tokio_util::sync::CancellationToken;

use office::{OfficeLabels, extract_docx_text, extract_xlsx_text, run_extractor_blocking};
use pdf::{format_ocr_truncation_notice, process_pdf_file_cancellable};
use pdfium::PdfiumRenderer;
use tiff_pages::TiffPageStep;

/// Result of extracting text from one file.
///
/// `path` echoes the input path string so callers can match results reliably
/// even when multiple files share a basename across directories. On per-file
/// extraction failure, `error` is `Some(user_friendly_message)`, `page_count`
/// is `0`, and `text` is empty; on success, `error` is `None`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct OcrPageResult {
    pub filename: String,
    pub path: String,
    pub text: String,
    pub page_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl OcrPageResult {
    pub(super) fn ok(filename: String, path: String, text: String, page_count: usize) -> Self {
        Self {
            filename,
            path,
            text,
            page_count,
            error: None,
        }
    }

    pub(super) fn err(filename: String, path: String, message: impl Into<String>) -> Self {
        Self {
            filename,
            path,
            text: String::new(),
            page_count: 0,
            error: Some(message.into()),
        }
    }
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
    #[error("{0}")]
    EndpointOffline(#[source] AppError),
    #[error("OCR cancelled")]
    Cancelled,
}

/// Supported file extensions for OCR.
const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "bmp", "webp", "tiff", "tif"];
const TEXT_EXTENSIONS: &[&str] = &["txt", "md", "csv"];
const PDF_EXTENSIONS: &[&str] = &["pdf"];
const OFFICE_EXTENSIONS: &[&str] = &["docx", "xlsx"];

/// Maximum file size for OCR processing (100 MB). Guards against OOM when
/// reading large images, text files, or PDFs into memory.
pub(super) const MAX_OCR_FILE_BYTES: u64 = 100 * 1024 * 1024;

/// Per-file timeout for vision model OCR calls. Prevents a single slow or
/// hung image from stalling the whole batch indefinitely.
const OCR_PER_FILE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Maximum number of pages to rasterize + OCR per scanned PDF or multi-page
/// TIFF. Bounds work and RAM usage for very large documents.
pub(super) const MAX_PDF_OCR_PAGES: usize = 50;

/// Maximum pixel dimension on either axis for images sent to the vision model
/// (both non-TIFF images and TIFF frames); larger images are downscaled cleanly
/// in memory.
pub(super) const MAX_IMAGE_OCR_DIM: u32 = 4096;

/// Maximum pixel area for non-TIFF images (50 MP — covers 48 MP phone photos
/// while fitting cleanly inside [`MAX_IMAGE_DECODE_ALLOC_BYTES`] at 4 B/px RGBA).
const MAX_IMAGE_PIXELS: u64 = 50_000_000;

/// Raw image size above which uncompressed formats (e.g. BMP) are re-encoded
/// to PNG before base64 encoding, keeping request payloads bounded.
const MAX_UNSCALED_IMAGE_BYTES: usize = 10 * 1024 * 1024;

/// Maximum decoded image allocation when downscaling a non-TIFF image (256 MiB,
/// aligned with [`MAX_IMAGE_PIXELS`] so valid 48 MP photos never fail as corrupt).
const MAX_IMAGE_DECODE_ALLOC_BYTES: u64 = 256 * 1024 * 1024;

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
pub(super) fn ocr_error_category(err: &OcrError) -> &'static str {
    match err {
        OcrError::FileNotFound(_) => "file_not_found",
        OcrError::UnsupportedType(_) => "unsupported_type",
        OcrError::ReadError(_) => "read_error",
        OcrError::PdfExtraction(_) => "pdf_extraction",
        OcrError::DocxExtraction(_) => "docx_extraction",
        OcrError::XlsxExtraction(_) => "xlsx_extraction",
        OcrError::ModelError(_) => "model_error",
        OcrError::FileTooLarge(_, _) => "file_too_large",
        OcrError::EndpointOffline(_) => "endpoint_offline",
        OcrError::Cancelled => "cancelled",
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

/// Open a regular (non-symlink) file with `O_NOFOLLOW` via
/// `medical_security::secure_fs::open_readonly_nofollow` and read up to
/// `max_bytes` using `Read::take(max_bytes + 1)`, eliminating both symlink and
/// growing-file TOCTOU windows.
pub(super) fn read_file_bounded_nofollow(path: &Path, max_bytes: u64) -> Result<Vec<u8>, OcrError> {
    let file = medical_security::secure_fs::open_readonly_nofollow(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            OcrError::FileNotFound("file not found".to_string())
        } else {
            OcrError::ReadError(e.to_string())
        }
    })?;
    let meta = file
        .metadata()
        .map_err(|e| OcrError::ReadError(e.to_string()))?;
    if meta.len() > max_bytes {
        return Err(OcrError::FileTooLarge(meta.len(), max_bytes));
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(16 * 1024 * 1024));
    let mut limited = file.take(max_bytes.saturating_add(1));
    limited
        .read_to_end(&mut buf)
        .map_err(|e| OcrError::ReadError(e.to_string()))?;
    if buf.len() as u64 > max_bytes {
        return Err(OcrError::FileTooLarge(buf.len() as u64, max_bytes));
    }
    Ok(buf)
}

/// Read a text file directly using `open_readonly_nofollow` + bounded read.
/// Uses lossy decoding so non-UTF-8 files (Latin-1, Windows-1252, etc.)
/// still produce usable text instead of a hard error.
fn read_text_file(path: &Path) -> Result<String, OcrError> {
    let bytes = read_file_bounded_nofollow(path, MAX_OCR_FILE_BYTES)?;
    Ok(String::from_utf8(bytes).unwrap_or_else(|e| {
        let lossy = String::from_utf8_lossy(e.as_bytes()).into_owned();
        tracing::warn!("OCR: text file was not valid UTF-8, decoded lossily");
        lossy
    }))
}

/// Inspect a user file's existence, symlink/regular-file status, directory
/// status, and byte size on a blocking worker thread.
enum FilePreflight {
    Ready,
    NotFound,
    IsDir,
    Empty,
    Symlink,
    TooLarge { size_bytes: u64 },
    MetadataError(std::io::ErrorKind),
}

fn inspect_file_blocking(path: &Path) -> FilePreflight {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return FilePreflight::NotFound,
        Err(e) => return FilePreflight::MetadataError(e.kind()),
    };
    if meta.file_type().is_symlink() {
        return FilePreflight::Symlink;
    }
    if meta.is_dir() {
        return FilePreflight::IsDir;
    }
    let len = meta.len();
    if len == 0 {
        return FilePreflight::Empty;
    }
    if len > MAX_OCR_FILE_BYTES {
        return FilePreflight::TooLarge { size_bytes: len };
    }
    FilePreflight::Ready
}

/// Validate a non-TIFF image file's magic header and pixel dimensions before
/// base64-encoding, rejecting corrupt/non-image payloads early and downscaling
/// oversized images in RAM without cloning on the pass-through path.
fn prepare_non_tiff_image_for_ocr(path: &Path) -> Result<(Vec<u8>, &'static str), OcrError> {
    let raw = read_file_bounded_nofollow(path, MAX_OCR_FILE_BYTES)?;
    prepare_non_tiff_image_bytes(raw, MAX_IMAGE_OCR_DIM, MAX_UNSCALED_IMAGE_BYTES)
}

fn prepare_non_tiff_image_bytes(
    raw: Vec<u8>,
    max_dim: u32,
    max_unscaled_bytes: usize,
) -> Result<(Vec<u8>, &'static str), OcrError> {
    use image::{ImageError, ImageFormat, ImageReader, Limits};

    let reader = ImageReader::new(Cursor::new(raw.as_slice()))
        .with_guessed_format()
        .map_err(|_| {
            OcrError::ReadError("File is not a valid image (failed to read header)".into())
        })?;

    let format = reader.format().ok_or_else(|| {
        OcrError::ReadError(
            "File is not a valid image (corrupt or unrecognized image header)".into(),
        )
    })?;

    let mime_subtype = match format {
        ImageFormat::Png => "png",
        ImageFormat::Jpeg => "jpeg",
        ImageFormat::Bmp => "bmp",
        ImageFormat::WebP => "webp",
        _ => {
            return Err(OcrError::ReadError(
                "Unsupported or mismatched image format in file header".into(),
            ));
        }
    };

    let (width, height) = reader.into_dimensions().map_err(|_| {
        OcrError::ReadError("Image header is corrupt or dimensions could not be read".into())
    })?;

    if width == 0 || height == 0 {
        return Err(OcrError::ReadError(format!(
            "Image has empty dimensions ({width}x{height})"
        )));
    }
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    if pixels > MAX_IMAGE_PIXELS {
        return Err(OcrError::ReadError(format!(
            "Image dimensions ({width}x{height}) exceed the 50 MP safety limit"
        )));
    }

    let needs_resize = width > max_dim || height > max_dim;
    // Only re-encode unresized images when the source format is uncompressed
    // (BMP): re-encoding an already-compressed >10 MB JPEG/WebP into lossless
    // PNG inflates the payload 2–4× instead of shrinking it.
    let needs_reencode =
        needs_resize || (format == ImageFormat::Bmp && raw.len() > max_unscaled_bytes);
    if !needs_reencode {
        return Ok((raw, mime_subtype));
    }

    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_IMAGE_DECODE_ALLOC_BYTES);
    let mut decode_reader = ImageReader::with_format(Cursor::new(raw.as_slice()), format);
    decode_reader.limits(limits);
    let img = decode_reader.decode().map_err(|e| match e {
        ImageError::Limits(_) => {
            OcrError::ReadError("Image exceeds memory safety limit and could not be decoded".into())
        }
        _ => OcrError::ReadError("Image data is corrupt and could not be decoded".into()),
    })?;
    drop(raw);
    let resized = if needs_resize {
        img.resize(max_dim, max_dim, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let mut png_bytes = Vec::new();
    resized
        .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
        .map_err(|_| OcrError::ReadError("Failed to encode normalized PNG image".into()))?;
    Ok((png_bytes, "png"))
}

/// Encode raw image bytes as a base64 data URL in a single pre-sized buffer.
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
    let prefix = format!("data:image/{mime};base64,");
    let encoded_len = base64::encoded_len(data.len(), true).unwrap_or(0);
    let mut out = String::with_capacity(prefix.len().saturating_add(encoded_len));
    out.push_str(&prefix);
    general_purpose::STANDARD.encode_string(data, &mut out);
    out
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

/// Build a CompletionRequest for a single image OCR call. Takes `image_data_url`
/// via `Into<String>` so callers with an owned URL move it without cloning.
fn build_image_ocr_request(image_data_url: impl Into<String>, model: &str) -> CompletionRequest {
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
                        url: image_data_url.into(),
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
/// Shared by the `Image` strategy, the scanned-PDF page loop, and the
/// screenshot-region-OCR feature in the app shell (which captures screen
/// pixels, never a file). `format` is the MIME subtype for the data URL
/// ("png", "jpeg", …). The response runs through [`clean_ocr_text`] — the
/// model's echo artifacts are stripped at this single choke point every OCR
/// consumer shares. Propagates [`OcrError::EndpointOffline`] verbatim when the
/// provider reports the endpoint unreachable.
pub async fn ocr_image_bytes(
    image_bytes: &[u8],
    format: &str,
    ocr_model: &str,
    provider: &Arc<dyn AiProvider>,
) -> Result<String, OcrError> {
    ocr_image_bytes_cancellable(image_bytes, format, ocr_model, provider, None).await
}

/// Cancellable variant of [`ocr_image_bytes`]. Returns [`OcrError::Cancelled`]
/// immediately if `cancel` is already cancelled or fires while awaiting the
/// vision model.
pub async fn ocr_image_bytes_cancellable(
    image_bytes: &[u8],
    format: &str,
    ocr_model: &str,
    provider: &Arc<dyn AiProvider>,
    cancel: Option<&CancellationToken>,
) -> Result<String, OcrError> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(OcrError::Cancelled);
    }
    let data_url = encode_image_as_data_url(image_bytes, format);
    let request = build_image_ocr_request(data_url, ocr_model);
    let timed = tokio::time::timeout(OCR_PER_FILE_TIMEOUT, provider.complete(request));
    let outcome = match cancel {
        Some(token) => tokio::select! {
            biased;
            _ = token.cancelled() => return Err(OcrError::Cancelled),
            res = timed => res,
        },
        None => timed.await,
    };
    match outcome {
        Ok(Ok(response)) => Ok(clean_ocr_text(response.content.trim())),
        Ok(Err(e @ AppError::EndpointOffline { .. })) => Err(OcrError::EndpointOffline(e)),
        Ok(Err(e)) => Err(OcrError::ModelError(e.to_string())),
        Err(_) => Err(OcrError::ModelError(
            "OCR timed out after 120 seconds".to_string(),
        )),
    }
}

/// Lazily decode and OCR a single- or multi-page TIFF file one frame at a time.
/// Drops each frame's PNG immediately after OCR, short-circuits on
/// `EndpointOffline` or `Cancelled`, emits inline notices for mid-document
/// frame decode failures instead of silently dropping trailing frames, and does
/// not count failed frames in `page_count`.
#[allow(clippy::too_many_arguments)]
async fn process_tiff_file(
    path: PathBuf,
    filename: String,
    path_str: String,
    file_ext: &'static str,
    ocr_model: &str,
    provider: &Arc<dyn AiProvider>,
    max_pages: usize,
    cancel: Option<&CancellationToken>,
) -> Result<OcrPageResult, OcrError> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(OcrError::Cancelled);
    }
    let open_res = tokio::task::spawn_blocking(move || {
        let raw = read_file_bounded_nofollow(&path, MAX_OCR_FILE_BYTES)?;
        tiff_pages::TiffPageDecoder::open(raw, max_pages)
    })
    .await;

    let mut decoder = match open_res {
        Ok(Ok(d)) => d,
        Ok(Err(e)) => {
            tracing::warn!(
                file_ext = %file_ext,
                error_kind = ocr_error_category(&e),
                "OCR: TIFF open failed"
            );
            return Ok(OcrPageResult::err(
                filename,
                path_str,
                format!("Could not read image file: {e}"),
            ));
        }
        Err(e) => {
            tracing::warn!(
                file_ext = %file_ext,
                is_panic = e.is_panic(),
                "OCR: TIFF open task failed"
            );
            return Ok(OcrPageResult::err(
                filename,
                path_str,
                "Image processing failed unexpectedly.",
            ));
        }
    };

    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(OcrError::Cancelled);
    }

    let is_multipage = decoder.is_multipage();
    if !is_multipage {
        let next_res = tokio::task::spawn_blocking(move || decoder.next_page()).await;
        let png_bytes = match next_res {
            Ok(Ok(Some((_, png)))) => png,
            Ok(Ok(None)) => {
                return Ok(OcrPageResult::err(
                    filename,
                    path_str,
                    "TIFF image contained no frames.",
                ));
            }
            Ok(Err(e)) => {
                tracing::warn!(
                    file_ext = %file_ext,
                    error_kind = ocr_error_category(&e),
                    "OCR: TIFF frame decode failed"
                );
                return Ok(OcrPageResult::err(
                    filename,
                    path_str,
                    format!("Could not read image file: {e}"),
                ));
            }
            Err(e) => {
                tracing::warn!(
                    file_ext = %file_ext,
                    is_panic = e.is_panic(),
                    "OCR: TIFF decode task failed"
                );
                return Ok(OcrPageResult::err(
                    filename,
                    path_str,
                    "Image processing failed unexpectedly.",
                ));
            }
        };

        tracing::info!(
            file_ext = %file_ext,
            bytes = png_bytes.len(),
            "OCR: sending single-frame TIFF to vision model"
        );
        let ocr_res =
            ocr_image_bytes_cancellable(&png_bytes, "png", ocr_model, provider, cancel).await;
        drop(png_bytes);
        return match ocr_res {
            Ok(text) if !text.is_empty() => Ok(OcrPageResult::ok(filename, path_str, text, 1)),
            Ok(_) => {
                tracing::warn!(
                    file_ext = %file_ext,
                    "OCR: vision model returned empty text"
                );
                Ok(OcrPageResult::err(
                    filename,
                    path_str,
                    "No text detected in this image. The model may not have recognized any text, or the image quality may be too low.",
                ))
            }
            Err(OcrError::Cancelled) => Err(OcrError::Cancelled),
            Err(OcrError::EndpointOffline(app_err)) => Err(OcrError::EndpointOffline(app_err)),
            Err(e) => {
                tracing::warn!(
                    file_ext = %file_ext,
                    error_kind = ocr_error_category(&e),
                    "OCR: vision model error"
                );
                Ok(OcrPageResult::err(
                    filename,
                    path_str,
                    format!("Vision model error: {e}. Check that your OCR model is running."),
                ))
            }
        };
    }

    // Multi-page TIFF: lazily decode one frame → OCR → drop PNG before next.
    let mut pages: Vec<String> = Vec::new();
    let mut ocr_done: usize = 0;
    let mut attempted_count: usize = 0;
    let mut decode_failed: Option<OcrError> = None;

    loop {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(OcrError::Cancelled);
        }
        let step = tokio::task::spawn_blocking(move || {
            let res = decoder.next_page_step();
            (decoder, res)
        })
        .await;

        let (next_decoder, frame_step) = match step {
            Ok(pair) => pair,
            Err(e) => {
                tracing::warn!(
                    file_ext = %file_ext,
                    is_panic = e.is_panic(),
                    "OCR: TIFF frame decode task failed"
                );
                return Ok(OcrPageResult::err(
                    filename,
                    path_str,
                    "Image processing failed unexpectedly.",
                ));
            }
        };
        decoder = next_decoder;

        let (page_num, png_bytes) = match frame_step {
            TiffPageStep::Page(page_num, png_bytes) => (page_num, png_bytes),
            TiffPageStep::Done => break,
            TiffPageStep::FrameDecodeError {
                page_num,
                error,
                can_continue,
            } => {
                tracing::warn!(
                    file_ext = %file_ext,
                    page = page_num,
                    error_kind = ocr_error_category(&error),
                    can_continue,
                    "OCR: multi-page TIFF frame decode failed"
                );
                attempted_count += 1;
                pages.push(format!(
                    "--- Page {page_num} ---\n[Page could not be decoded for OCR.]"
                ));
                decode_failed.get_or_insert(error);
                if can_continue {
                    continue;
                }
                break;
            }
        };

        attempted_count += 1;
        let ocr_res =
            ocr_image_bytes_cancellable(&png_bytes, "png", ocr_model, provider, cancel).await;
        drop(png_bytes);

        match ocr_res {
            Ok(t) if !t.is_empty() => {
                pages.push(format!("--- Page {page_num} ---\n{t}"));
                ocr_done += 1;
            }
            Ok(_) => {
                pages.push(format!(
                    "--- Page {page_num} ---\n[No text detected on this page.]"
                ));
                ocr_done += 1;
            }
            Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
            Err(OcrError::EndpointOffline(app_err)) => {
                return Err(OcrError::EndpointOffline(app_err));
            }
            Err(e) => {
                tracing::warn!(
                    file_ext = %file_ext,
                    page = page_num,
                    error_kind = ocr_error_category(&e),
                    "OCR: TIFF page failed"
                );
                pages.push(format!("--- Page {page_num} ---\n[Page OCR failed: {e}]"));
            }
        }
    }

    if let Some(e) = decode_failed
        && ocr_done == 0
    {
        return Ok(OcrPageResult::err(
            filename,
            path_str,
            format!("Could not read image file: {e}"),
        ));
    }

    if ocr_done == 0 {
        return Ok(OcrPageResult::err(
            filename,
            path_str,
            "Could not extract text from any page of this TIFF image.",
        ));
    }

    let total_pages = tokio::task::spawn_blocking(move || decoder.finish_total_pages())
        .await
        .unwrap_or(attempted_count);

    if total_pages > attempted_count {
        pages.push(format_ocr_truncation_notice(
            ocr_done,
            attempted_count,
            total_pages,
            false,
        ));
    }

    let text = pages.join("\n\n");
    tracing::info!(
        file_ext = %file_ext,
        pages = ocr_done,
        total_pages,
        chars = text.len(),
        "OCR: multi-page TIFF OCR'd"
    );
    Ok(OcrPageResult::ok(filename, path_str, text, ocr_done))
}

/// Extract text from a list of document file paths.
///
/// Each file is classified by extension and processed accordingly:
/// - Text files (txt/md/csv): read directly on `spawn_blocking`, no model call
/// - Images (png/jpg/jpeg/bmp/webp/tiff/tif): validated and sent to the local
///   vision model (multi-page TIFFs are decoded lazily frame-by-frame)
/// - PDFs: native per-page extraction via `pdf-extract`; sparse/scanned pages
///   are rendered lazily via pdfium and OCR'd through the vision model
/// - DOCX: extract text from `word/document.xml` via ZIP + quick-xml
/// - XLSX: bounded ZIP pre-check + streaming cell extraction via calamine
///
/// Per-file extraction errors produce an [`OcrPageResult`] with `error: Some(...)`
/// and `page_count: 0` so one bad file does not abort the rest of the batch.
/// `OcrError::EndpointOffline` short-circuits immediately so the UI offline
/// recovery dialog can trigger. Duplicate paths are deduplicated.
pub async fn extract_text(
    file_paths: &[String],
    ocr_model: &str,
    provider: Arc<dyn AiProvider>,
) -> Result<Vec<OcrPageResult>, OcrError> {
    extract_text_cancellable(file_paths, ocr_model, provider, None, None).await
}

/// Cancellable variant of [`extract_text`] that also supports lazy on-demand
/// pdfium initialization (using `pdfium_data_dir` ONLY when a PDF actually
/// requires rasterization) and aborts promptly with [`OcrError::Cancelled`]
/// whenever `cancel` fires at file/page boundaries or during VLM calls.
pub async fn extract_text_cancellable(
    file_paths: &[String],
    ocr_model: &str,
    provider: Arc<dyn AiProvider>,
    pdfium_data_dir: Option<PathBuf>,
    cancel: Option<CancellationToken>,
) -> Result<Vec<OcrPageResult>, OcrError> {
    let mut results = Vec::with_capacity(file_paths.len());
    let mut seen = std::collections::HashSet::new();

    for path_str in file_paths {
        if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return Err(OcrError::Cancelled);
        }
        if !seen.insert(path_str.clone()) {
            continue;
        }

        let path = PathBuf::from(path_str);
        let filename = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unknown".to_string());
        // Never log patient-derived filenames or arbitrary suffixes — log only
        // a closed allowlisted file-type category (#11 / R2-10).
        let file_ext = safe_ocr_file_type_label(&path);

        // Offload filesystem metadata / symlink inspection from async workers.
        let inspect_path = path.clone();
        let preflight =
            match tokio::task::spawn_blocking(move || inspect_file_blocking(&inspect_path)).await {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(
                        file_ext = %file_ext,
                        is_panic = e.is_panic(),
                        "OCR: file preflight task failed"
                    );
                    results.push(OcrPageResult::err(
                        filename,
                        path_str.clone(),
                        "File inspection failed unexpectedly.",
                    ));
                    continue;
                }
            };

        match preflight {
            FilePreflight::NotFound => {
                tracing::warn!(file_ext = %file_ext, "OCR: file not found, skipping");
                results.push(OcrPageResult::err(
                    filename,
                    path_str.clone(),
                    "File not found. It may have been moved or deleted.",
                ));
                continue;
            }
            FilePreflight::Symlink => {
                tracing::warn!(file_ext = %file_ext, "OCR: refusing symlink input");
                results.push(OcrPageResult::err(
                    filename,
                    path_str.clone(),
                    "Symlinks are not supported for document OCR.",
                ));
                continue;
            }
            FilePreflight::IsDir => {
                results.push(OcrPageResult::err(
                    filename,
                    path_str.clone(),
                    "Folders are not supported. Drop individual files.",
                ));
                continue;
            }
            FilePreflight::Empty => {
                results.push(OcrPageResult::err(
                    filename,
                    path_str.clone(),
                    "File is empty (0 bytes).",
                ));
                continue;
            }
            FilePreflight::TooLarge { size_bytes } => {
                let limit_mb = MAX_OCR_FILE_BYTES / (1024 * 1024);
                let size_mb = size_bytes / (1024 * 1024);
                tracing::warn!(
                    file_ext = %file_ext,
                    size_bytes,
                    limit_bytes = MAX_OCR_FILE_BYTES,
                    "OCR: file exceeds size limit, returning error result"
                );
                results.push(OcrPageResult::err(
                    filename,
                    path_str.clone(),
                    format!(
                        "File too large for OCR: {size_mb} MB exceeds the {limit_mb} MB limit."
                    ),
                ));
                continue;
            }
            FilePreflight::MetadataError(io_kind) => {
                tracing::warn!(file_ext = %file_ext, ?io_kind, "OCR: cannot read metadata, skipping");
                results.push(OcrPageResult::err(
                    filename,
                    path_str.clone(),
                    format!("Cannot read file properties ({io_kind:?})."),
                ));
                continue;
            }
            FilePreflight::Ready => {}
        }

        let strategy = match classify(&path) {
            Ok(s) => s,
            Err(e) => {
                let ext_str = path.extension().and_then(|e| e.to_str()).unwrap_or("");
                tracing::warn!(
                    file_ext = %file_ext,
                    error_kind = ocr_error_category(&e),
                    "OCR: unsupported file type"
                );
                results.push(OcrPageResult::err(
                    filename,
                    path_str.clone(),
                    format!(
                        "Unsupported file type: .{ext_str}. Supported: PDF, PNG, JPG, BMP, WebP, TIFF, TXT, MD, CSV, DOCX, XLSX."
                    ),
                ));
                continue;
            }
        };

        match strategy {
            OcrStrategy::TextFile => {
                let text_path = path.clone();
                let read_res =
                    tokio::task::spawn_blocking(move || read_text_file(&text_path)).await;
                match read_res {
                    Ok(Ok(text)) => {
                        tracing::info!(
                            file_ext = %file_ext,
                            chars = text.len(),
                            "OCR: text file read"
                        );
                        results.push(OcrPageResult::ok(filename, path_str.clone(), text, 1));
                    }
                    Ok(Err(e)) => {
                        tracing::warn!(
                            file_ext = %file_ext,
                            error_kind = ocr_error_category(&e),
                            "OCR: text read failed"
                        );
                        results.push(OcrPageResult::err(
                            filename,
                            path_str.clone(),
                            format!("Could not read text file: {e}"),
                        ));
                    }
                    Err(e) => {
                        tracing::warn!(
                            file_ext = %file_ext,
                            is_panic = e.is_panic(),
                            "OCR: text read task failed"
                        );
                        results.push(OcrPageResult::err(
                            filename,
                            path_str.clone(),
                            "Text file processing failed unexpectedly.",
                        ));
                    }
                }
            }
            OcrStrategy::Pdf => {
                let res = process_pdf_file_cancellable(
                    &path,
                    filename,
                    path_str.clone(),
                    ocr_model,
                    &provider,
                    MAX_PDF_OCR_PAGES,
                    Arc::new(PdfiumRenderer::new(pdfium_data_dir.clone())),
                    cancel.as_ref(),
                )
                .await?;
                results.push(res);
            }
            OcrStrategy::Docx => {
                results.push(
                    run_extractor_blocking(
                        filename,
                        path_str.clone(),
                        &path,
                        &OfficeLabels {
                            kind: "docx",
                            noun: "Word document",
                            empty_msg: "No text found in this Word document.",
                        },
                        extract_docx_text,
                    )
                    .await,
                );
            }
            OcrStrategy::Xlsx => {
                results.push(
                    run_extractor_blocking(
                        filename,
                        path_str.clone(),
                        &path,
                        &OfficeLabels {
                            kind: "xlsx",
                            noun: "spreadsheet",
                            empty_msg: "No data found in this spreadsheet.",
                        },
                        extract_xlsx_text,
                    )
                    .await,
                );
            }
            OcrStrategy::Image => {
                let ext_str = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_lowercase())
                    .unwrap_or_else(|| "png".to_string());
                let is_tiff = ext_str == "tiff" || ext_str == "tif";

                if is_tiff {
                    let res = process_tiff_file(
                        path,
                        filename,
                        path_str.clone(),
                        file_ext,
                        ocr_model,
                        &provider,
                        MAX_PDF_OCR_PAGES,
                        cancel.as_ref(),
                    )
                    .await?;
                    results.push(res);
                    continue;
                }

                // Non-TIFF image: validate header/dimensions & downscale if huge
                // inside `spawn_blocking` before base64-encoding.
                let img_path = path.clone();
                let prepared =
                    tokio::task::spawn_blocking(move || prepare_non_tiff_image_for_ocr(&img_path))
                        .await;

                let (image_data, format_str) = match prepared {
                    Ok(Ok(pair)) => pair,
                    Ok(Err(e)) => {
                        tracing::warn!(
                            file_ext = %file_ext,
                            error_kind = ocr_error_category(&e),
                            "OCR: image validation/read failed"
                        );
                        results.push(OcrPageResult::err(
                            filename,
                            path_str.clone(),
                            format!("Could not read image file: {e}"),
                        ));
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(
                            file_ext = %file_ext,
                            is_panic = e.is_panic(),
                            "OCR: image task failed"
                        );
                        results.push(OcrPageResult::err(
                            filename,
                            path_str.clone(),
                            "Image processing failed unexpectedly.",
                        ));
                        continue;
                    }
                };

                tracing::info!(
                    file_ext = %file_ext,
                    bytes = image_data.len(),
                    "OCR: sending image to vision model"
                );
                match ocr_image_bytes_cancellable(
                    &image_data,
                    format_str,
                    ocr_model,
                    &provider,
                    cancel.as_ref(),
                )
                .await
                {
                    Ok(text) if !text.is_empty() => {
                        results.push(OcrPageResult::ok(filename, path_str.clone(), text, 1));
                    }
                    Ok(_) => {
                        tracing::warn!(
                            file_ext = %file_ext,
                            "OCR: vision model returned empty text"
                        );
                        results.push(OcrPageResult::err(
                            filename,
                            path_str.clone(),
                            "No text detected in this image. The model may not have recognized any text, or the image quality may be too low.",
                        ));
                    }
                    Err(OcrError::Cancelled) => {
                        return Err(OcrError::Cancelled);
                    }
                    Err(OcrError::EndpointOffline(app_err)) => {
                        return Err(OcrError::EndpointOffline(app_err));
                    }
                    Err(e) => {
                        tracing::warn!(
                            file_ext = %file_ext,
                            error_kind = ocr_error_category(&e),
                            "OCR: vision model error"
                        );
                        results.push(OcrPageResult::err(
                            filename,
                            path_str.clone(),
                            format!(
                                "Vision model error: {e}. Check that your OCR model is running."
                            ),
                        ));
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
    use std::sync::Mutex;

    use futures_core::Stream;
    use medical_core::error::{AppError, AppResult, OfflineReason, ServiceKind};
    use medical_core::types::ToolDef;
    use medical_core::types::ai::{
        CompletionRequest, CompletionResponse, ModelInfo, StreamChunk, ToolCompletionResponse,
    };

    use office::{
        DOCX_TRUNCATION_NOTICE, XLSX_TRUNCATION_NOTICE, extract_docx_text_with_limits,
        extract_xlsx_text_with_limits, resolve_xml_entity,
    };
    use pdf::{
        MIN_NATIVE_PDF_PAGE_CHARS, extract_native_pdf_pages_from_bytes, extract_pdf_text,
        page_needs_ocr, process_pdf_file, validate_pdf_page_for_extract,
    };
    use pdfium::{
        MAX_PDF_RENDER_DIM, MAX_PDF_RENDER_PIXELS, PDFIUM_INTEGRITY_FILE, PDFIUM_UNAVAILABLE_MSG,
        PDFIUM_VERSION_FILE, PdfPageRenderer, PdfiumIntegrityReceipt, cached_pdfium_dir,
        compute_bounded_pdf_render_dims, ensure_private_pdfium_dir, install_pdfium_from_tgz_bytes,
        pdfium_sha256, pdfium_target, render_pdf_pages, verify_pdfium_dir,
    };

    type MockPageRenderFn = Box<dyn Fn(usize) -> Result<Option<Vec<u8>>, String> + Send + Sync>;

    /// Configurable mock [`PdfPageRenderer`] for unit testing lazy page-by-page
    /// rendering, lazy pdfium init, partial failures, and offline short-circuiting.
    struct MockPdfRenderer {
        count_result: Result<usize, String>,
        ensure_ready_calls: std::sync::atomic::AtomicUsize,
        rendered_pages: Mutex<Vec<usize>>,
        page_fn: MockPageRenderFn,
    }

    impl MockPdfRenderer {
        fn fixed(total_pages: usize) -> Arc<Self> {
            Arc::new(Self {
                count_result: Ok(total_pages),
                ensure_ready_calls: std::sync::atomic::AtomicUsize::new(0),
                rendered_pages: Mutex::new(Vec::new()),
                page_fn: Box::new(move |p| {
                    if p >= 1 && p <= total_pages {
                        Ok(Some(tiny_png_bytes()))
                    } else {
                        Ok(None)
                    }
                }),
            })
        }

        fn unavailable() -> Arc<Self> {
            Arc::new(Self {
                count_result: Err(PDFIUM_UNAVAILABLE_MSG.to_string()),
                ensure_ready_calls: std::sync::atomic::AtomicUsize::new(0),
                rendered_pages: Mutex::new(Vec::new()),
                page_fn: Box::new(|_| Err(PDFIUM_UNAVAILABLE_MSG.to_string())),
            })
        }

        fn with_page_fn(
            total_pages: usize,
            page_fn: impl Fn(usize) -> Result<Option<Vec<u8>>, String> + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                count_result: Ok(total_pages),
                ensure_ready_calls: std::sync::atomic::AtomicUsize::new(0),
                rendered_pages: Mutex::new(Vec::new()),
                page_fn: Box::new(page_fn),
            })
        }

        fn rendered(&self) -> Vec<usize> {
            self.rendered_pages.lock().unwrap().clone()
        }

        fn ensure_ready_count(&self) -> usize {
            self.ensure_ready_calls
                .load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl PdfPageRenderer for MockPdfRenderer {
        fn ensure_ready(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>>
        {
            self.ensure_ready_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }

        fn page_count(&self, _pdf_bytes: &[u8]) -> Result<usize, String> {
            self.count_result.clone()
        }

        fn render_page(
            &self,
            _pdf_bytes: &[u8],
            page_num: usize,
        ) -> Result<Option<Vec<u8>>, String> {
            self.rendered_pages.lock().unwrap().push(page_num);
            (self.page_fn)(page_num)
        }
    }

    #[test]
    fn pdfium_asset_has_pinned_hash() {
        let (asset, _, _) = pdfium_target();
        assert!(
            pdfium_sha256(asset).is_some(),
            "no pinned SHA-256 for this platform's pdfium asset {asset}"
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

    fn install_synthetic_pdfium(data_dir: &Path, body: &[u8]) -> PathBuf {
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

        let mut bytes = std::fs::read(&lib_path).unwrap();
        bytes[0] ^= 0x01;
        std::fs::write(&lib_path, &bytes).unwrap();

        assert_eq!(cached_pdfium_dir(data_dir.path()), None);
        let err = verify_pdfium_dir(&pdfium_dir).expect_err("tampered binary must fail");
        assert!(err.contains("SHA-256"), "got: {err}");
        let init_err = init_pdfium(&pdfium_dir).expect_err("init_pdfium must reject before dlopen");
        assert!(init_err.contains("SHA-256"), "got: {init_err}");
    }

    #[test]
    fn pdfium_cache_rejects_missing_or_mismatched_integrity_receipt() {
        let data_dir = tempfile::tempdir().unwrap();
        let pdfium_dir = install_synthetic_pdfium(data_dir.path(), b"authentic-pdfium-library");
        let receipt_path = pdfium_dir.join(PDFIUM_INTEGRITY_FILE);

        let mut receipt: PdfiumIntegrityReceipt =
            serde_json::from_slice(&std::fs::read(&receipt_path).unwrap()).unwrap();
        receipt.archive_sha256 = "0".repeat(64);
        std::fs::write(&receipt_path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        assert_eq!(cached_pdfium_dir(data_dir.path()), None);
        assert!(verify_pdfium_dir(&pdfium_dir).is_err());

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

        let decoy = data_dir.path().join("real-copy.bin");
        std::fs::rename(&lib_path, &decoy).unwrap();
        symlink(&decoy, &lib_path).unwrap();

        assert_eq!(cached_pdfium_dir(data_dir.path()), None);
        let err = verify_pdfium_dir(&pdfium_dir).expect_err("symlinked lib must fail");
        assert!(err.contains("symlink"), "unexpected error: {err}");
        let init_err = init_pdfium(&pdfium_dir).expect_err("init_pdfium must reject symlinked lib");
        assert!(init_err.contains("symlink"), "unexpected error: {init_err}");

        std::fs::remove_file(&lib_path).unwrap();
        std::fs::rename(&decoy, &lib_path).unwrap();
        assert!(verify_pdfium_dir(&pdfium_dir).is_ok());

        let receipt_path = pdfium_dir.join(PDFIUM_INTEGRITY_FILE);
        let receipt_decoy = data_dir.path().join("receipt-copy.json");
        std::fs::rename(&receipt_path, &receipt_decoy).unwrap();
        symlink(&receipt_decoy, &receipt_path).unwrap();
        assert_eq!(cached_pdfium_dir(data_dir.path()), None);
        assert!(verify_pdfium_dir(&pdfium_dir).is_err());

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
        assert!(avail_err.contains("symlink"), "got: {avail_err}");
    }

    #[test]
    fn compute_bounded_pdf_render_dims_clamps_huge_and_malformed_mediaboxes() {
        // Standard US Letter (8.5 × 11 in = 612 × 792 pt) at 150 DPI → 1275 × 1650 px.
        let (w, h) = compute_bounded_pdf_render_dims(612.0, 792.0, 150);
        assert_eq!((w, h), (1275, 1650));

        // Oversized 200 × 200 in poster (14,400 × 14,400 pt) must clamp to <= MAX_PDF_RENDER_DIM
        // and total pixels <= MAX_PDF_RENDER_PIXELS.
        let (pw, ph) = compute_bounded_pdf_render_dims(14_400.0, 14_400.0, 150);
        assert!(pw <= MAX_PDF_RENDER_DIM && ph <= MAX_PDF_RENDER_DIM);
        assert!(
            (pw as u64) * (ph as u64) <= MAX_PDF_RENDER_PIXELS,
            "pixel area {}x{} exceeded budget",
            pw,
            ph
        );

        // Tall ECG strip (8.5 × 200 in = 612 × 14,400 pt) preserves aspect ratio without OOM.
        let (sw, sh) = compute_bounded_pdf_render_dims(612.0, 14_400.0, 150);
        assert!((1..=MAX_PDF_RENDER_DIM).contains(&sw));
        assert!((1..=MAX_PDF_RENDER_DIM).contains(&sh));
        assert!(sh > sw);

        // Degenerate zero/negative/NaN dimensions clamp safely to >= 1.
        assert_eq!(compute_bounded_pdf_render_dims(0.0, -50.0, 150), (1, 1));
        assert_eq!(
            compute_bounded_pdf_render_dims(f32::NAN, f32::INFINITY, 150),
            (1, 1)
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
        assert_eq!(
            classify(Path::new("report.txt")).unwrap(),
            OcrStrategy::TextFile
        );
    }

    #[test]
    fn classify_png_is_image() {
        assert_eq!(classify(Path::new("scan.png")).unwrap(), OcrStrategy::Image);
    }

    #[test]
    fn classify_pdf_is_pdf() {
        assert_eq!(classify(Path::new("doc.pdf")).unwrap(), OcrStrategy::Pdf);
    }

    #[test]
    fn classify_docx_is_office() {
        assert_eq!(classify(Path::new("doc.docx")).unwrap(), OcrStrategy::Docx);
    }

    #[test]
    fn classify_xlsx_is_office() {
        assert_eq!(
            classify(Path::new("sheet.xlsx")).unwrap(),
            OcrStrategy::Xlsx
        );
    }

    #[test]
    fn classify_tiff_is_image() {
        assert_eq!(
            classify(Path::new("scan.tiff")).unwrap(),
            OcrStrategy::Image
        );
    }

    fn write_synthetic_docx(path: &Path, xml: &[u8]) {
        use std::io::Write;
        let file = std::fs::File::create(path).expect("create docx");
        let mut zip = zip::ZipWriter::new(file);
        zip.start_file(
            "word/document.xml",
            zip::write::SimpleFileOptions::default(),
        )
        .expect("start entry");
        zip.write_all(xml).expect("write xml");
        zip.finish().expect("finish zip");
    }

    #[test]
    fn extract_docx_text_unescapes_entities_and_splits_paragraphs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("test.docx");
        write_synthetic_docx(
            &path,
            b"<w:document><w:body>\
              <w:p><w:r><w:t>Chest pain &amp; shortness of breath</w:t></w:r></w:p>\
              <w:p><w:r><w:t>Second line</w:t></w:r></w:p>\
              </w:body></w:document>",
        );

        let text = extract_docx_text(&path).expect("extract");
        assert!(
            text.contains("Chest pain & shortness of breath"),
            "got: {text:?}"
        );
        assert!(text.contains('\n'), "got: {text:?}");
        assert!(text.contains("Second line"), "got: {text:?}");
    }

    /// L4 regression: `<w:br/>`, `<w:cr/>`, and `<w:tab/>` must emit newlines
    /// and tabs so adjacent tokens inside a paragraph never concatenate.
    #[test]
    fn extract_docx_text_preserves_breaks_and_tabs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("breaks.docx");
        write_synthetic_docx(
            &path,
            b"<w:document><w:body>\
              <w:p><w:r><w:t>HbA1c</w:t><w:tab/><w:t>7.2%</w:t><w:br/><w:t>LDL</w:t><w:tab/><w:t>3.1</w:t><w:cr/><w:t>HDL 1.4</w:t></w:r></w:p>\
              </w:body></w:document>",
        );

        let text = extract_docx_text(&path).expect("extract");
        assert_eq!(text, "HbA1c\t7.2%\nLDL\t3.1\nHDL 1.4");
    }

    #[test]
    fn extract_docx_text_handles_malformed_xml_gracefully() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("malformed.docx");
        write_synthetic_docx(
            &path,
            b"<w:document><w:body><w:p><w:r><w:t>Partial clinical text</w:t></w:r></w:p><w:p><w:unclosed",
        );

        let text = extract_docx_text(&path).expect("partial extraction on malformed XML");
        assert!(text.contains("Partial clinical text"), "got: {text:?}");
    }

    #[test]
    fn resolves_xml_entities() {
        assert_eq!(resolve_xml_entity("amp").as_deref(), Some("&"));
        assert_eq!(resolve_xml_entity("#38").as_deref(), Some("&"));
        assert_eq!(resolve_xml_entity("#x26").as_deref(), Some("&"));
        assert_eq!(resolve_xml_entity("#x1F600").as_deref(), Some("😀"));
        assert_eq!(resolve_xml_entity("nbsp"), None, "unknown entities skip");
    }

    /// Build a minimal valid `.xlsx` ZIP archive readable by `calamine` with
    /// one or more sheets of inline string rows.
    fn write_synthetic_xlsx(path: &Path, sheets: &[(&str, Vec<Vec<&str>>)]) {
        use std::io::Write;
        let file = std::fs::File::create(path).expect("create xlsx");
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();

        // [Content_Types].xml
        let mut ct = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>"#,
        );
        for i in 1..=sheets.len() {
            ct.push_str(&format!(
                r#"<Override PartName="/xl/worksheets/sheet{i}.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>"#
            ));
        }
        ct.push_str("</Types>");
        zip.start_file("[Content_Types].xml", opts).unwrap();
        zip.write_all(ct.as_bytes()).unwrap();

        // _rels/.rels
        zip.start_file("_rels/.rels", opts).unwrap();
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#,
        )
        .unwrap();

        // xl/workbook.xml + xl/_rels/workbook.xml.rels
        let mut wb = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets>"#,
        );
        let mut wb_rels = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
        );
        for (idx, (name, _)) in sheets.iter().enumerate() {
            let n = idx + 1;
            wb.push_str(&format!(
                r#"<sheet name="{name}" sheetId="{n}" r:id="rId{n}"/>"#
            ));
            wb_rels.push_str(&format!(
                r#"<Relationship Id="rId{n}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet{n}.xml"/>"#
            ));
        }
        wb.push_str("</sheets></workbook>");
        wb_rels.push_str("</Relationships>");
        zip.start_file("xl/workbook.xml", opts).unwrap();
        zip.write_all(wb.as_bytes()).unwrap();
        zip.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
        zip.write_all(wb_rels.as_bytes()).unwrap();

        for (idx, (_, rows)) in sheets.iter().enumerate() {
            let n = idx + 1;
            let mut sheet_xml = String::from(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>"#,
            );
            for (r_idx, row) in rows.iter().enumerate() {
                let r_num = r_idx + 1;
                sheet_xml.push_str(&format!(r#"<row r="{r_num}">"#));
                for (c_idx, val) in row.iter().enumerate() {
                    let col = (b'A' + (c_idx as u8)) as char;
                    sheet_xml.push_str(&format!(
                        r#"<c r="{col}{r_num}" t="inlineStr"><is><t>{val}</t></is></c>"#
                    ));
                }
                sheet_xml.push_str("</row>");
            }
            sheet_xml.push_str("</sheetData></worksheet>");
            zip.start_file(format!("xl/worksheets/sheet{n}.xml"), opts)
                .unwrap();
            zip.write_all(sheet_xml.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn extract_xlsx_text_valid_empty_corrupt_zipbomb_and_truncation() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();

        // 1. Valid multi-sheet workbook
        let valid = dir.path().join("labs.xlsx");
        write_synthetic_xlsx(
            &valid,
            &[
                ("CBC", vec![vec!["Test", "Value"], vec!["WBC", "6.8"]]),
                ("Lipids", vec![vec!["LDL", "2.9"]]),
            ],
        );
        let text = extract_xlsx_text(&valid).expect("valid xlsx");
        assert!(text.contains("--- Sheet: CBC ---"), "got: {text}");
        assert!(text.contains("WBC\t6.8"), "got: {text}");
        assert!(text.contains("--- Sheet: Lipids ---"), "got: {text}");
        assert!(text.contains("LDL\t2.9"), "got: {text}");

        // 2. Empty sheet workbook still extracts sheet header without crashing
        let empty = dir.path().join("empty.xlsx");
        write_synthetic_xlsx(&empty, &[("Sheet1", vec![])]);
        let empty_text = extract_xlsx_text(&empty).expect("empty xlsx");
        assert!(empty_text.contains("--- Sheet: Sheet1 ---"));

        // 3. Corrupt / non-ZIP file returns error
        let corrupt = dir.path().join("corrupt.xlsx");
        std::fs::write(&corrupt, b"not a zip archive at all").unwrap();
        assert!(extract_xlsx_text(&corrupt).is_err());

        // 4. Zip-bomb / uncompressed-size cap rejection
        let bomb = dir.path().join("bomb.xlsx");
        {
            let f = std::fs::File::create(&bomb).unwrap();
            let mut zip = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            zip.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
            // Highly compressible 128 KB payload — tiny on disk, exceeds 32 KB test cap.
            zip.write_all(&vec![b'A'; 128 * 1024]).unwrap();
            zip.finish().unwrap();
        }
        let bomb_err = extract_xlsx_text_with_limits(&bomb, 32 * 1024, 1024 * 1024)
            .expect_err("zip bomb exceeding uncompressed limit must be rejected");
        assert!(
            bomb_err.to_string().contains("uncompressed size exceeds"),
            "got: {bomb_err}"
        );

        // 5. Extracted text size truncation appends explicit notice
        let truncated = extract_xlsx_text_with_limits(&valid, 50 * 1024 * 1024, 28)
            .expect("truncation should succeed with notice");
        assert!(
            truncated.contains(XLSX_TRUNCATION_NOTICE),
            "expected truncation notice, got: {truncated}"
        );
    }

    #[test]
    fn non_tiff_image_validation_rejects_corrupt_and_downscales_oversized() {
        // Corrupt / text payload disguised as PNG is rejected before base64.
        let err =
            prepare_non_tiff_image_bytes(b"this is not an image".to_vec(), 4096, 10 * 1024 * 1024)
                .expect_err("corrupt non-image bytes must be rejected");
        assert!(err.to_string().contains("not a valid image"), "got: {err}");

        // Valid small PNG passes through unchanged.
        let png = tiny_png_bytes();
        let (out, fmt) = prepare_non_tiff_image_bytes(png.clone(), 4096, 10 * 1024 * 1024)
            .expect("valid png should pass");
        assert_eq!(fmt, "png");
        assert_eq!(out, png);

        // Oversized dimension (above test cap of 4 px) is downscaled cleanly to PNG.
        let wide_img = image::RgbImage::from_pixel(12, 6, image::Rgb([10, 20, 30]));
        let mut wide_png = Vec::new();
        image::DynamicImage::ImageRgb8(wide_img)
            .write_to(&mut Cursor::new(&mut wide_png), image::ImageFormat::Png)
            .unwrap();
        let (scaled_bytes, scaled_fmt) =
            prepare_non_tiff_image_bytes(wide_png, 4, 10 * 1024 * 1024)
                .expect("oversized image should downscale");
        assert_eq!(scaled_fmt, "png");
        let decoded = image::load_from_memory(&scaled_bytes).expect("valid scaled png");
        assert!(decoded.width() <= 4 && decoded.height() <= 4);

        // Already-compressed JPEG exceeding `max_unscaled_bytes` (with dims <= max_dim)
        // must NOT be inflated into a lossless PNG; uncompressed BMP MUST re-encode to PNG.
        let sample = image::RgbImage::from_pixel(8, 8, image::Rgb([120, 80, 40]));
        let mut jpeg_bytes = Vec::new();
        image::DynamicImage::ImageRgb8(sample.clone())
            .write_to(&mut Cursor::new(&mut jpeg_bytes), image::ImageFormat::Jpeg)
            .unwrap();
        let (jpeg_out, jpeg_fmt) = prepare_non_tiff_image_bytes(jpeg_bytes.clone(), 4096, 1)
            .expect("jpeg within dim limit passes through");
        assert_eq!(jpeg_fmt, "jpeg");
        assert_eq!(jpeg_out, jpeg_bytes);

        let mut bmp_bytes = Vec::new();
        image::DynamicImage::ImageRgb8(sample)
            .write_to(&mut Cursor::new(&mut bmp_bytes), image::ImageFormat::Bmp)
            .unwrap();
        let (bmp_out, bmp_fmt) = prepare_non_tiff_image_bytes(bmp_bytes, 4096, 1)
            .expect("oversized bmp re-encodes to png");
        assert_eq!(bmp_fmt, "png");
        assert_eq!(&bmp_out[..8], b"\x89PNG\r\n\x1a\n");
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

    #[test]
    fn build_image_ocr_request_caps_generation() {
        let req = build_image_ocr_request("data:image/png;base64,iVBOR=", "glm-ocr");
        assert_eq!(req.max_tokens, Some(OCR_MAX_TOKENS));
        assert_eq!(OCR_MAX_TOKENS, 4096);
    }

    #[test]
    fn ocr_system_prompt_forbids_repetition() {
        let lower = OCR_SYSTEM_PROMPT.to_lowercase();
        assert!(lower.contains("exactly once"));
        assert!(lower.contains("repeat") || lower.contains("echo"));
    }

    #[test]
    fn encode_image_as_data_url_produces_valid_prefix() {
        let data = b"\x89PNG\r\n\x1a\n";
        let url = encode_image_as_data_url(data, "png");
        assert!(url.starts_with("data:image/png;base64,"));
    }

    #[tokio::test]
    async fn extract_pdf_text_from_real_pdf() {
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
        assert!(text.contains("Hello PDF"));

        let path_str = path.to_string_lossy().to_string();
        let provider: Arc<dyn AiProvider> = Arc::new(NullProvider);
        let results = extract_text(std::slice::from_ref(&path_str), "unused", provider)
            .await
            .expect("import the synthetic PDF");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].filename, "test.pdf");
        assert_eq!(results[0].path, path_str);
        assert_eq!(results[0].page_count, 1);
        assert!(results[0].error.is_none());
        assert!(results[0].text.contains("Hello PDF"));
    }

    #[tokio::test]
    async fn malformed_pdf_reports_failure_and_preserves_the_next_file() {
        let dir = tempfile::tempdir().unwrap();
        let broken = dir.path().join("broken.pdf");
        let next = dir.path().join("next.txt");
        std::fs::write(&broken, b"%PDF-1.5\nnot a valid PDF object tree\n").unwrap();
        std::fs::write(&next, "synthetic next document").unwrap();

        let broken_str = broken.to_string_lossy().to_string();
        let next_str = next.to_string_lossy().to_string();
        let provider: Arc<dyn AiProvider> = Arc::new(NullProvider);
        let results = extract_text(&[broken_str.clone(), next_str.clone()], "unused", provider)
            .await
            .expect("one malformed input must not abort the import batch");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].filename, "broken.pdf");
        assert_eq!(results[0].path, broken_str);
        assert_eq!(results[0].page_count, 0);
        assert!(results[0].text.is_empty());
        assert!(
            results[0]
                .error
                .as_deref()
                .is_some_and(|e| e.starts_with("PDF could not be parsed:")),
            "expected structured error, got: {:?}",
            results[0]
        );
        assert_eq!(results[1].path, next_str);
        assert_eq!(results[1].text, "synthetic next document");
        assert_eq!(results[1].page_count, 1);
        assert!(results[1].error.is_none());
    }

    /// M1 + M4: verify `OcrPageResult.path` and `error` across per-file errors
    /// (missing, empty, directory, unsupported extension, symlink) and
    /// path-deduplication.
    #[cfg(unix)]
    #[tokio::test]
    async fn extract_text_populates_path_and_structured_errors_for_edge_cases() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.txt");
        let empty = dir.path().join("empty.txt");
        std::fs::write(&empty, b"").unwrap();
        let subdir = dir.path().join("folder");
        std::fs::create_dir(&subdir).unwrap();
        let bad_ext = dir.path().join("archive.bin");
        std::fs::write(&bad_ext, b"binary").unwrap();
        let real = dir.path().join("ok.txt");
        std::fs::write(&real, "HbA1c 6.4%").unwrap();
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let paths: Vec<String> = vec![
            missing.to_string_lossy().into_owned(),
            empty.to_string_lossy().into_owned(),
            subdir.to_string_lossy().into_owned(),
            bad_ext.to_string_lossy().into_owned(),
            link.to_string_lossy().into_owned(),
            real.to_string_lossy().into_owned(),
            real.to_string_lossy().into_owned(), // duplicate — deduped
        ];

        let provider: Arc<dyn AiProvider> = Arc::new(NullProvider);
        let results = extract_text(&paths, "unused", provider)
            .await
            .expect("batch returns structured per-file results");
        assert_eq!(results.len(), 6, "duplicate path must be deduped");

        // All 5 error cases have error: Some(...), page_count: 0, text: ""
        for (idx, expected_path) in paths[..5].iter().enumerate() {
            assert_eq!(&results[idx].path, expected_path);
            assert_eq!(results[idx].page_count, 0);
            assert!(results[idx].text.is_empty());
            assert!(
                results[idx].error.is_some(),
                "expected error for {expected_path}: {:?}",
                results[idx]
            );
        }
        assert!(results[4].error.as_deref().unwrap().contains("Symlink"));

        // Final valid file succeeds with error: None
        assert_eq!(results[5].path, paths[5]);
        assert_eq!(results[5].page_count, 1);
        assert_eq!(results[5].text, "HbA1c 6.4%");
        assert!(results[5].error.is_none());

        // Serialization omits `error` on success and includes it on failure
        let ok_json = serde_json::to_value(&results[5]).unwrap();
        assert!(ok_json.get("error").is_none());
        assert_eq!(ok_json["path"], paths[5]);
        let err_json = serde_json::to_value(&results[0]).unwrap();
        assert!(err_json["error"].is_string());
    }

    fn build_object_stream_reference_cycle_pdf() -> Vec<u8> {
        let content_stream: &[u8] = b"BT /F1 24 Tf 72 700 Td (Hello PDF) Tj ET";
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

        offsets.insert(7, out.len());
        let mut entries: Vec<u8> = Vec::new();
        for num in 0u32..=8 {
            let (etype, field2, field3): (u8, u32, u8) = match num {
                0 => (0, 0, 0xFF),
                6 => (2, 8, 0),
                7 => (1, 0, 0),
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
        assert!(results[0].text.contains("Hello PDF"));
        assert_eq!(results[1].text, "synthetic next document");
        assert_eq!(results[1].page_count, 1);
    }

    fn write_encrypted_hello_pdf(path: &Path) {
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
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("encrypted.pdf");
        write_encrypted_hello_pdf(&path);

        let text = extract_pdf_text(&path).expect("parse the encrypted text PDF");
        assert!(text.contains("Hello PDF"));

        let provider: Arc<dyn AiProvider> = Arc::new(NullProvider);
        let results = extract_text(&[path.to_string_lossy().to_string()], "unused", provider)
            .await
            .expect("import the encrypted PDF");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].filename, "encrypted.pdf");
        assert_eq!(results[0].page_count, 1);
        assert!(results[0].text.contains("Hello PDF"));
    }

    fn write_garbage_xobject_pdf(path: &Path) {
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
        assert!(results[0].text.contains("Hello PDF"));
        assert_eq!(results[1].text, "synthetic next document");
        assert_eq!(results[1].page_count, 1);
    }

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
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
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
        assert!(build.success());

        let target_dir = std::env::var("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| workspace_root.join("target"));
        let bin = target_dir
            .join("release")
            .join("examples")
            .join("ocr_release_batch");
        assert!(bin.exists());

        let dir = tempfile::tempdir().unwrap();
        let garbage = dir.path().join("garbage-xobject.pdf");
        write_garbage_xobject_pdf(&garbage);
        let missing_mediabox = dir.path().join("missing-mediabox.pdf");
        write_missing_mediabox_pdf(&missing_mediabox);
        let encrypted = dir.path().join("encrypted.pdf");
        write_encrypted_hello_pdf(&encrypted);
        let cycle = dir.path().join("cycle.pdf");
        std::fs::write(&cycle, build_object_stream_reference_cycle_pdf()).unwrap();
        let broken = dir.path().join("broken.pdf");
        std::fs::write(&broken, b"%PDF-1.5\nnot a valid PDF object tree\n").unwrap();
        let next = dir.path().join("next.txt");
        std::fs::write(&next, "synthetic next document").unwrap();

        let batch: Vec<PathBuf> = vec![garbage, missing_mediabox, encrypted, cycle, broken, next];

        let mut child = std::process::Command::new(&bin)
            .arg("--show-text")
            .args(&batch)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn the release batch probe");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if std::time::Instant::now() > deadline {
                        let _ = child.kill();
                        panic!("release batch probe exceeded the 600s deadline");
                    }
                    std::thread::sleep(std::time::Duration::from_millis(250));
                }
                Err(e) => panic!("failed to poll the probe process: {e}"),
            }
        };
        let output = child.wait_with_output().expect("collect probe output");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(status.code(), Some(0));
        assert!(stdout.contains("panic_abort=true"));
        assert!(stdout.contains(&format!("BATCH-COMPLETE files={}", batch.len())));
    }

    #[test]
    fn extract_pdf_text_returns_error_for_nonexistent_file() {
        let result = extract_pdf_text(Path::new("/nonexistent/path/test.pdf"));
        assert!(result.is_err());
    }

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

    /// Provider that always fails with `AppError::EndpointOffline` and counts calls.
    struct OfflineProvider {
        calls: Mutex<usize>,
    }

    impl OfflineProvider {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(0),
            })
        }

        fn call_count(&self) -> usize {
            *self.calls.lock().unwrap()
        }
    }

    #[async_trait::async_trait]
    impl AiProvider for OfflineProvider {
        fn name(&self) -> &str {
            "offline-mock"
        }
        async fn available_models(&self) -> AppResult<Vec<ModelInfo>> {
            Ok(vec![])
        }
        async fn complete(&self, _req: CompletionRequest) -> AppResult<CompletionResponse> {
            *self.calls.lock().unwrap() += 1;
            Err(AppError::EndpointOffline {
                service: ServiceKind::AiProvider,
                endpoint: "http://192.168.1.99:11434".into(),
                reason: OfflineReason::ConnectionRefused,
                provider_name: "Ollama".into(),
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

    /// Mock vision provider that returns a scripted sequence of `Result<String, AppError>`.
    struct ScriptedVisionProvider {
        outcomes: Mutex<std::collections::VecDeque<AppResult<String>>>,
        calls: Mutex<Vec<CompletionRequest>>,
    }

    impl ScriptedVisionProvider {
        fn new(outcomes: impl IntoIterator<Item = AppResult<String>>) -> Arc<Self> {
            Arc::new(Self {
                outcomes: Mutex::new(outcomes.into_iter().collect()),
                calls: Mutex::new(Vec::new()),
            })
        }

        fn ok_responses(responses: impl IntoIterator<Item = impl Into<String>>) -> Arc<Self> {
            Self::new(responses.into_iter().map(|s| Ok(s.into())))
        }

        fn call_count(&self) -> usize {
            self.calls.lock().unwrap().len()
        }

        fn calls(&self) -> Vec<CompletionRequest> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl AiProvider for ScriptedVisionProvider {
        fn name(&self) -> &str {
            "mock-vision"
        }
        async fn available_models(&self) -> AppResult<Vec<ModelInfo>> {
            Ok(vec![])
        }
        async fn complete(&self, req: CompletionRequest) -> AppResult<CompletionResponse> {
            self.calls.lock().unwrap().push(req);
            let next = self
                .outcomes
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok("default ocr text".to_string()))?;
            Ok(CompletionResponse {
                content: next,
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

    #[tokio::test]
    async fn extract_text_txt_file_returns_content_directly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "Patient has hypertension.").unwrap();
        let path_str = path.to_string_lossy().to_string();

        let provider: Arc<dyn AiProvider> = Arc::new(NullProvider);
        let results = extract_text(std::slice::from_ref(&path_str), "glm-ocr", provider)
            .await
            .unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].filename, "notes.txt");
        assert_eq!(results[0].path, path_str);
        assert!(results[0].text.contains("hypertension"));
        assert_eq!(results[0].page_count, 1);
        assert!(results[0].error.is_none());
    }

    #[test]
    fn pdfium_unavailable_message_is_descriptive() {
        assert!(PDFIUM_UNAVAILABLE_MSG.contains("pdfium"));
        let lower = PDFIUM_UNAVAILABLE_MSG.to_lowercase();
        assert!(lower.contains("download") || lower.contains("internet"));
        assert!(!lower.contains("install"));
    }

    #[ignore = "requires network to download pdfium on first run"]
    #[tokio::test]
    async fn renders_pdf_when_pdfium_initialized() {
        let data_dir = tempfile::tempdir().unwrap();
        ensure_pdfium_initialized(data_dir.path())
            .await
            .expect("ensure should download + bind pdfium");

        let dir = tempfile::tempdir().unwrap();
        let pdf_path = dir.path().join("scan.pdf");
        write_multipage_text_pdf(&pdf_path, &["Scanned PDF OCR test"]);

        let rendered = render_pdf_pages(&pdf_path).expect("render should succeed");
        assert!(!rendered.pages.is_empty());
        assert_eq!(rendered.total_pages, 1);
        let (_, png) = &rendered.pages[0];
        assert!(png.len() > 100);
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    }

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
        assert!(page_needs_ocr(""));
        assert!(page_needs_ocr("   \n\t  "));
        assert!(page_needs_ocr(
            "FAX FROM: VALLEY CLINIC  2026-01-15  PAGE 1/3"
        ));
        assert!(page_needs_ocr("CONFIDENTIAL - PRINTED FROM EHR"));
        assert!(page_needs_ocr(&"a".repeat(MIN_NATIVE_PDF_PAGE_CHARS - 1)));
        assert!(!page_needs_ocr(&"a".repeat(MIN_NATIVE_PDF_PAGE_CHARS)));
        assert!(!page_needs_ocr(
            "Patient presents for annual follow-up of hypertension. BP 124/78 mmHg. Continue lisinopril 10 mg daily."
        ));
    }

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
            .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
            .expect("encode tiny png");
        out
    }

    #[tokio::test]
    async fn extract_text_multipage_tiff_ocrs_all_frames_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fax.tiff");
        let raw = tiff_pages::tests::build_synthetic_multipage_rgb_tiff(3);
        std::fs::write(&path, raw).unwrap();

        let mock = ScriptedVisionProvider::ok_responses([
            "Fax page 1: Patient referral",
            "Fax page 2: Lab panel results",
            "Fax page 3: Medication list",
        ]);
        let provider: Arc<dyn AiProvider> = mock.clone();

        let results = extract_text(&[path.to_string_lossy().into_owned()], "qwen3-vl", provider)
            .await
            .expect("extract 3-frame TIFF");

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].filename, "fax.tiff");
        assert_eq!(results[0].page_count, 3);
        assert!(results[0].error.is_none());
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
        assert!(p1 < p2 && p2 < p3);
        assert!(!text.contains("[Truncated:"));
    }

    #[tokio::test]
    async fn extract_text_multipage_tiff_enforces_page_cap_and_truncation_notice() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long-fax.tif");
        let total = MAX_PDF_OCR_PAGES + 2; // 52 frames
        let raw = tiff_pages::tests::build_synthetic_multipage_rgb_tiff(total);
        std::fs::write(&path, raw).unwrap();

        let mock =
            ScriptedVisionProvider::ok_responses((1..=total).map(|i| format!("Fax body {i}")));
        let provider: Arc<dyn AiProvider> = mock.clone();

        let results = extract_text(&[path.to_string_lossy().into_owned()], "glm-ocr", provider)
            .await
            .expect("extract capped multi-page TIFF");

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].page_count, MAX_PDF_OCR_PAGES);
        assert_eq!(mock.call_count(), MAX_PDF_OCR_PAGES);
        assert!(results[0].text.contains(&format!(
            "[Truncated: only the first {MAX_PDF_OCR_PAGES} of {total} pages were OCR'd.]"
        )));
    }

    #[tokio::test]
    async fn extract_text_single_frame_tiff_preserves_single_image_format() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("single.tiff");
        let raw = tiff_pages::tests::build_synthetic_multipage_rgb_tiff(1);
        std::fs::write(&path, raw).unwrap();

        let mock = ScriptedVisionProvider::ok_responses(["Single scan text"]);
        let provider: Arc<dyn AiProvider> = mock.clone();

        let results = extract_text(&[path.to_string_lossy().into_owned()], "glm-ocr", provider)
            .await
            .expect("extract 1-frame TIFF");

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].page_count, 1);
        assert_eq!(results[0].text, "Single scan text");
        assert!(results[0].error.is_none());
        assert_eq!(mock.call_count(), 1);
    }

    /// M6 + Imp #2: multi-page TIFF short-circuits immediately on the first
    /// `EndpointOffline` failure without burning attempts on frames 2..N.
    #[tokio::test]
    async fn multipage_tiff_short_circuits_immediately_on_endpoint_offline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("offline-fax.tiff");
        let raw = tiff_pages::tests::build_synthetic_multipage_rgb_tiff(10);
        std::fs::write(&path, raw).unwrap();

        let offline = OfflineProvider::new();
        let provider: Arc<dyn AiProvider> = offline.clone();

        let err = extract_text(&[path.to_string_lossy().into_owned()], "glm-ocr", provider)
            .await
            .expect_err("offline server must propagate OcrError::EndpointOffline");

        assert!(
            matches!(
                err,
                OcrError::EndpointOffline(AppError::EndpointOffline { .. })
            ),
            "expected EndpointOffline, got: {err:?}"
        );
        assert_eq!(
            offline.call_count(),
            1,
            "must short-circuit after frame 1 without burning frames 2..10"
        );
    }

    /// M6 + Imp #2: scanned PDF short-circuits immediately on page 1 when the
    /// vision server is offline, never rendering or OCR'ing pages 2..N.
    #[tokio::test]
    async fn scanned_pdf_short_circuits_lazily_on_endpoint_offline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scanned-10p.pdf");
        write_multipage_text_pdf(&path, &["", "", "", "", "", "", "", "", "", ""]);

        let offline = OfflineProvider::new();
        let provider: Arc<dyn AiProvider> = offline.clone();
        let renderer = MockPdfRenderer::fixed(10);

        let err = process_pdf_file(
            &path,
            "scanned-10p.pdf".to_string(),
            path.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider,
            MAX_PDF_OCR_PAGES,
            renderer.clone(),
        )
        .await
        .expect_err("offline server must propagate OcrError::EndpointOffline");

        assert!(matches!(
            err,
            OcrError::EndpointOffline(AppError::EndpointOffline { .. })
        ));
        assert_eq!(
            offline.call_count(),
            1,
            "vision provider must only be called once"
        );
        assert_eq!(
            renderer.rendered(),
            vec![1],
            "lazy renderer must render ONLY page 1 before short-circuiting"
        );
    }

    /// M6: single non-TIFF image propagates `OcrError::EndpointOffline` cleanly,
    /// while a corrupt `.png` is rejected as a per-file error without calling the provider.
    #[tokio::test]
    async fn single_image_propagates_offline_and_rejects_corrupt_header() {
        let dir = tempfile::tempdir().unwrap();
        let valid_png = dir.path().join("scan.png");
        std::fs::write(&valid_png, tiny_png_bytes()).unwrap();
        let corrupt_png = dir.path().join("corrupt.png");
        std::fs::write(&corrupt_png, b"not a png file").unwrap();

        let offline = OfflineProvider::new();
        let provider: Arc<dyn AiProvider> = offline.clone();

        // Corrupt PNG rejected locally — provider never called.
        let res = extract_text(
            &[corrupt_png.to_string_lossy().into_owned()],
            "glm-ocr",
            provider.clone(),
        )
        .await
        .expect("corrupt image yields per-file error");
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].page_count, 0);
        assert!(res[0].error.is_some());
        assert_eq!(offline.call_count(), 0);

        // Valid PNG against offline provider propagates EndpointOffline.
        let err = extract_text(
            &[valid_png.to_string_lossy().into_owned()],
            "glm-ocr",
            provider,
        )
        .await
        .expect_err("offline provider must return OcrError::EndpointOffline");
        assert!(matches!(
            err,
            OcrError::EndpointOffline(AppError::EndpointOffline { .. })
        ));
        assert_eq!(offline.call_count(), 1);
    }

    /// M1: failed PDF pages (non-offline model error) must NOT increment
    /// `page_count` or `ocr_done`; if ALL pages fail, return structured error.
    #[tokio::test]
    async fn failed_pdf_pages_do_not_inflate_page_count() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("partial-fail.pdf");
        write_multipage_text_pdf(&path, &["", "", ""]);

        // Page 1 succeeds, page 2 fails with 500, page 3 succeeds → page_count == 2.
        let mock = ScriptedVisionProvider::new([
            Ok("Page 1 text".into()),
            Err(AppError::ai_provider("500 internal error")),
            Ok("Page 3 text".into()),
        ]);
        let provider: Arc<dyn AiProvider> = mock.clone();
        let res = process_pdf_file(
            &path,
            "partial-fail.pdf".into(),
            path.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider,
            MAX_PDF_OCR_PAGES,
            MockPdfRenderer::fixed(3),
        )
        .await
        .expect("partial failure returns OcrPageResult");

        assert!(res.error.is_none());
        assert_eq!(
            res.page_count, 2,
            "failed page 2 must NOT count in page_count"
        );
        assert!(res.text.contains("Page 1 text"));
        assert!(res.text.contains("[Page OCR failed:"));
        assert!(res.text.contains("Page 3 text"));

        // If ALL 3 pages fail, return structured per-file error with page_count == 0.
        let all_fail = ScriptedVisionProvider::new([
            Err(AppError::ai_provider("err1")),
            Err(AppError::ai_provider("err2")),
            Err(AppError::ai_provider("err3")),
        ]);
        let res_fail = process_pdf_file(
            &path,
            "partial-fail.pdf".into(),
            path.to_string_lossy().into_owned(),
            "glm-ocr",
            &(all_fail as Arc<dyn AiProvider>),
            MAX_PDF_OCR_PAGES,
            MockPdfRenderer::fixed(3),
        )
        .await
        .expect("all-failed PDF returns structured error result");
        assert_eq!(res_fail.page_count, 0);
        assert!(res_fail.text.is_empty());
        assert!(res_fail.error.is_some());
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
        let renderer = MockPdfRenderer::with_page_fn(2, |_| {
            panic!("pdfium must not be invoked for text-rich native PDFs")
        });
        let result = process_pdf_file(
            &path,
            "digital-consult.pdf".to_string(),
            path.to_string_lossy().into_owned(),
            "unused",
            &provider,
            MAX_PDF_OCR_PAGES,
            renderer.clone(),
        )
        .await
        .unwrap();

        assert_eq!(result.page_count, 2);
        assert!(result.error.is_none());
        assert!(renderer.rendered().is_empty());
        let p1 = result
            .text
            .find("Cardiology consultation note")
            .expect("page 1");
        let p2 = result.text.find("Assessment and plan").expect("page 2");
        assert!(p1 < p2);
    }

    #[tokio::test]
    async fn hybrid_pdf_fax_header_triggers_ocr() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("faxed-lab.pdf");
        write_multipage_text_pdf(&path, &["FAX FROM: VALLEY LABS  2026-01-15  P1/1"]);

        let mock = ScriptedVisionProvider::ok_responses([
            "HbA1c: 7.4% (Ref <5.7%)\nCreatinine: 88 umol/L",
        ]);
        let provider: Arc<dyn AiProvider> = mock.clone();
        let renderer = MockPdfRenderer::fixed(1);

        let result = process_pdf_file(
            &path,
            "faxed-lab.pdf".to_string(),
            path.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider,
            MAX_PDF_OCR_PAGES,
            renderer.clone(),
        )
        .await
        .unwrap();

        assert_eq!(renderer.rendered(), vec![1]);
        assert_eq!(mock.call_count(), 1);
        assert_eq!(result.page_count, 1);
        assert!(result.error.is_none());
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
                "",
                "FAX STAMP: CLINIC 2026-02-01 P3/4",
                "Page four digital medication reconciliation: Metformin 1000 mg BID, Empagliflozin 10 mg daily, Atorvastatin 20 mg QHS.",
            ],
        );

        let mock = ScriptedVisionProvider::ok_responses([
            "Scanned ECG report: Sinus rhythm, rate 72 bpm.",
            "Scanned lab table: Fasting glucose 9.2 mmol/L.",
        ]);
        let provider: Arc<dyn AiProvider> = mock.clone();
        let renderer = MockPdfRenderer::fixed(4);

        let result = process_pdf_file(
            &path,
            "hybrid-chart.pdf".to_string(),
            path.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider,
            MAX_PDF_OCR_PAGES,
            renderer.clone(),
        )
        .await
        .unwrap();

        assert_eq!(renderer.rendered(), vec![2, 3]);
        assert_eq!(mock.call_count(), 2);
        assert_eq!(result.page_count, 4);
        assert!(result.error.is_none());

        let text = &result.text;
        let idx1 = text
            .find("--- Page 1 ---\nPage one digital cover note")
            .unwrap();
        let idx2 = text.find("--- Page 2 ---\nScanned ECG report").unwrap();
        let idx3 = text.find("--- Page 3 ---\nScanned lab table").unwrap();
        let idx4 = text
            .find("--- Page 4 ---\nPage four digital medication reconciliation")
            .unwrap();
        assert!(idx1 < idx2 && idx2 < idx3 && idx3 < idx4);
    }

    #[tokio::test]
    async fn hybrid_pdf_enforces_max_ocr_pages_and_truncation_notice() {
        let dir = tempfile::tempdir().unwrap();
        let scanned_path = dir.path().join("all-scanned.pdf");
        write_multipage_text_pdf(&scanned_path, &["FAX 1/4", "FAX 2/4", "FAX 3/4", "FAX 4/4"]);

        let mock = ScriptedVisionProvider::ok_responses(["OCR p1", "OCR p2"]);
        let provider: Arc<dyn AiProvider> = mock.clone();
        let renderer = MockPdfRenderer::fixed(4);
        let result = process_pdf_file(
            &scanned_path,
            "all-scanned.pdf".to_string(),
            scanned_path.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider,
            2,
            renderer.clone(),
        )
        .await
        .unwrap();

        assert_eq!(renderer.rendered(), vec![1, 2]);
        assert_eq!(result.page_count, 2);
        assert_eq!(mock.call_count(), 2);
        assert!(
            result
                .text
                .contains("[Truncated: only the first 2 of 4 pages were OCR'd.]")
        );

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

        let mock2 = ScriptedVisionProvider::ok_responses(["OCR scan 2", "OCR scan 3"]);
        let provider2: Arc<dyn AiProvider> = mock2.clone();
        let renderer2 = MockPdfRenderer::fixed(5);
        let result2 = process_pdf_file(
            &mixed_path,
            "mixed-capped.pdf".to_string(),
            mixed_path.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider2,
            2,
            renderer2.clone(),
        )
        .await
        .unwrap();

        assert_eq!(renderer2.rendered(), vec![2, 3]);
        assert_eq!(result2.page_count, 4);
        assert_eq!(mock2.call_count(), 2);
        assert!(result2.text.contains("Native page one"));
        assert!(result2.text.contains("OCR scan 2"));
        assert!(result2.text.contains("OCR scan 3"));
        assert!(result2.text.contains("Native page five"));
        assert!(
            result2
                .text
                .contains("[Truncated: only the first 2 of 3 scanned pages were OCR'd.]")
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
            mixed_path.to_string_lossy().into_owned(),
            "unused",
            &provider,
            MAX_PDF_OCR_PAGES,
            MockPdfRenderer::unavailable(),
        )
        .await
        .unwrap();

        assert_eq!(result.page_count, 1);
        assert!(result.error.is_none());
        assert!(
            result
                .text
                .contains("Native page one has rich digital text")
        );
        assert!(result.text.contains(PDFIUM_UNAVAILABLE_MSG));

        // Purely blank scanned PDF returns structured error with page_count = 0.
        let blank_path = dir.path().join("blank-offline.pdf");
        write_multipage_text_pdf(&blank_path, &[""]);
        let blank_res = process_pdf_file(
            &blank_path,
            "blank-offline.pdf".to_string(),
            blank_path.to_string_lossy().into_owned(),
            "unused",
            &provider,
            MAX_PDF_OCR_PAGES,
            MockPdfRenderer::unavailable(),
        )
        .await
        .unwrap();
        assert_eq!(blank_res.page_count, 0);
        assert!(blank_res.text.is_empty());
        assert_eq!(blank_res.error.as_deref(), Some(PDFIUM_UNAVAILABLE_MSG));
    }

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
            "MediaBox" => media_box,
            "Resources" => resources_id,
            "Contents" => p1_stream,
        });

        let p2_stream = doc.add_object(Stream::new(dictionary! {}, vec![]));
        let p2_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => p2_stream,
        });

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

        let mock = ScriptedVisionProvider::ok_responses([
            "OCR recovered page 2 labs",
            "OCR recovered page 3 meds",
        ]);
        let provider: Arc<dyn AiProvider> = mock.clone();
        let renderer = MockPdfRenderer::fixed(3);

        let result = process_pdf_file(
            &path,
            "early-stop.pdf".to_string(),
            path.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider,
            MAX_PDF_OCR_PAGES,
            renderer.clone(),
        )
        .await
        .unwrap();

        assert_eq!(renderer.rendered(), vec![2, 3]);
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

        let mock_cap = ScriptedVisionProvider::ok_responses(["OCR recovered page 2 labs"]);
        let provider_cap: Arc<dyn AiProvider> = mock_cap.clone();
        let renderer_cap = MockPdfRenderer::fixed(3);
        let capped = process_pdf_file(
            &path,
            "early-stop.pdf".to_string(),
            path.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider_cap,
            1,
            renderer_cap.clone(),
        )
        .await
        .unwrap();

        assert_eq!(renderer_cap.rendered(), vec![2]);
        assert_eq!(capped.page_count, 2);
        assert!(capped.text.contains("Page one digital consult note"));
        assert!(capped.text.contains("OCR recovered page 2 labs"));
        assert!(
            capped
                .text
                .contains("[Truncated: only the first 1 of 2 scanned pages were OCR'd.]")
        );
    }

    #[tokio::test]
    async fn fax_stamped_pdf_when_pdfium_unavailable_flags_every_sparse_page() {
        let dir = tempfile::tempdir().unwrap();
        let provider: Arc<dyn AiProvider> = Arc::new(NullProvider);

        let one_page = dir.path().join("fax-1p.pdf");
        write_multipage_text_pdf(&one_page, &["FAX FROM LAB P.1"]);
        let res1 = process_pdf_file(
            &one_page,
            "fax-1p.pdf".to_string(),
            one_page.to_string_lossy().into_owned(),
            "unused",
            &provider,
            MAX_PDF_OCR_PAGES,
            MockPdfRenderer::unavailable(),
        )
        .await
        .unwrap();
        assert_eq!(res1.page_count, 1);
        assert!(res1.text.contains("FAX FROM LAB P.1"));
        assert!(res1.text.contains(PDFIUM_UNAVAILABLE_MSG));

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
            multi.to_string_lossy().into_owned(),
            "unused",
            &provider,
            MAX_PDF_OCR_PAGES,
            MockPdfRenderer::unavailable(),
        )
        .await
        .unwrap();
        assert_eq!(res3.page_count, 3);
        assert!(res3.text.contains("Rich digital referral summary"));
        assert!(res3.text.contains(&format!(
            "--- Page 2 ---\nFAX FROM LAB P.2\n{PDFIUM_UNAVAILABLE_MSG}"
        )));
        assert!(res3.text.contains(&format!(
            "--- Page 3 ---\nFAX FROM LAB P.3\n{PDFIUM_UNAVAILABLE_MSG}"
        )));
        let p1_block = res3
            .text
            .split("--- Page 2 ---")
            .next()
            .expect("page 1 block");
        assert!(!p1_block.contains(PDFIUM_UNAVAILABLE_MSG));
    }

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

        let mock = ScriptedVisionProvider::ok_responses(["OCR page 2 body"]);
        let provider: Arc<dyn AiProvider> = mock.clone();
        let renderer = MockPdfRenderer::with_page_fn(2, |p| {
            if p == 2 {
                Ok(Some(tiny_png_bytes()))
            } else {
                Ok(None)
            }
        });
        let result = process_pdf_file(
            &path,
            "short-render.pdf".to_string(),
            path.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider,
            MAX_PDF_OCR_PAGES,
            renderer,
        )
        .await
        .unwrap();

        // Page 1 (native) + page 2 (OCR) succeeded; unrendered page 3 does NOT inflate page_count.
        assert_eq!(result.page_count, 2);
        assert!(result.text.contains("Rich native cover page"));
        assert!(result.text.contains("--- Page 2 ---\nOCR page 2 body"));
        assert!(
            result
                .text
                .contains("--- Page 3 ---\n[Page could not be rendered for OCR.]")
        );

        let mock2 = ScriptedVisionProvider::ok_responses(Vec::<String>::new());
        let provider2: Arc<dyn AiProvider> = mock2;
        let renderer2 = MockPdfRenderer::with_page_fn(1, |_| Ok(None));
        let result2 = process_pdf_file(
            &path,
            "short-render.pdf".to_string(),
            path.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider2,
            MAX_PDF_OCR_PAGES,
            renderer2,
        )
        .await
        .unwrap();

        // Only page 1 (native) succeeded; missing fax-stamped page 2 preserves header + notice.
        assert_eq!(result2.page_count, 1);
        assert!(
            result2
                .text
                .contains("--- Page 2 ---\nFAX STAMP P.2\n[Page could not be rendered for OCR.]")
        );
    }

    /// Build a PDF whose page 2 lacks an inherited `MediaBox` (the exact shape
    /// that panics `pdf-extract`'s `output_doc_inner` under `panic = "abort"`).
    fn write_missing_mediabox_pdf(path: &Path) {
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
        let media_box = Object::Array(vec![
            Object::Integer(0),
            Object::Integer(0),
            Object::Integer(612),
            Object::Integer(792),
        ]);
        let p1_content = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![72.into(), 720.into()]),
                Operation::new(
                    "Tj",
                    vec![Object::string_literal(
                        "Page one digital clinical summary with well over fifty characters of native text.",
                    )],
                ),
                Operation::new("ET", vec![]),
            ],
        };
        let p1_stream = doc.add_object(Stream::new(dictionary! {}, p1_content.encode().unwrap()));
        let p1_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => media_box,
            "Resources" => resources_id,
            "Contents" => p1_stream,
        });
        // Page 2 has NO MediaBox and parent /Pages has NO MediaBox.
        let p2_stream = doc.add_object(Stream::new(dictionary! {}, vec![]));
        let p2_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => p2_stream,
        });

        let pages = Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            (
                "Kids",
                Object::Array(vec![Object::Reference(p1_id), Object::Reference(p2_id)]),
            ),
            ("Count", Object::Integer(2)),
        ]);
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        doc.save(path).unwrap();
    }

    #[test]
    fn validate_pdf_page_rejects_malformed_mediabox_artbox_dangling_refs_and_cycles() {
        use pdf_extract::{Dictionary, Document, Object};

        // 1. Missing MediaBox on page 2 -> pre-validator returns false before pdf-extract is called.
        let dir = tempfile::tempdir().unwrap();
        let missing_mb = dir.path().join("missing-mb.pdf");
        write_missing_mediabox_pdf(&missing_mb);
        let bytes = std::fs::read(&missing_mb).unwrap();
        let doc = Document::load_mem(&bytes).unwrap();
        let pages = doc.get_pages();
        assert!(validate_pdf_page_for_extract(&doc, pages[&1]));
        assert!(!validate_pdf_page_for_extract(&doc, pages[&2]));

        // 2. Short MediaBox (< 4 elements), non-numeric MediaBox, dangling MediaBox ref,
        //    malformed ArtBox, and `/Parent` cycle are all rejected without panicking.
        let mut crafted = Document::with_version("1.5");
        let short_mb = crafted.add_object(Object::Dictionary(Dictionary::from_iter([(
            "MediaBox",
            Object::Array(vec![Object::Integer(0), Object::Integer(0)]),
        )])));
        assert!(!validate_pdf_page_for_extract(&crafted, short_mb));

        let bad_type_mb = crafted.add_object(Object::Dictionary(Dictionary::from_iter([(
            "MediaBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Name(b"oops".to_vec()),
                Object::Integer(792),
            ]),
        )])));
        assert!(!validate_pdf_page_for_extract(&crafted, bad_type_mb));

        let dangling_mb = crafted.add_object(Object::Dictionary(Dictionary::from_iter([(
            "MediaBox",
            Object::Reference((999, 0)),
        )])));
        assert!(!validate_pdf_page_for_extract(&crafted, dangling_mb));

        let bad_artbox = crafted.add_object(Object::Dictionary(Dictionary::from_iter([
            (
                "MediaBox",
                Object::Array(vec![
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Integer(612),
                    Object::Integer(792),
                ]),
            ),
            ("ArtBox", Object::Array(vec![Object::Integer(10)])),
        ])));
        assert!(!validate_pdf_page_for_extract(&crafted, bad_artbox));

        let cyc_a = crafted.new_object_id();
        let cyc_b = crafted.new_object_id();
        crafted.objects.insert(
            cyc_a,
            Object::Dictionary(Dictionary::from_iter([(
                "Parent",
                Object::Reference(cyc_b),
            )])),
        );
        crafted.objects.insert(
            cyc_b,
            Object::Dictionary(Dictionary::from_iter([(
                "Parent",
                Object::Reference(cyc_a),
            )])),
        );
        assert!(!validate_pdf_page_for_extract(&crafted, cyc_a));
    }

    #[test]
    fn native_pdf_extraction_enforces_page_and_byte_caps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("many-pages.pdf");
        let body =
            "Clinical note body exceeding fifty non-whitespace characters easily for page testing.";
        write_multipage_text_pdf(&path, &[body, body, body, body, body]);
        let bytes = std::fs::read(&path).unwrap();

        let page_capped =
            extract_native_pdf_pages_from_bytes(&bytes, "pdf", 2, 1024 * 1024).expect("page cap");
        assert_eq!(page_capped.pages.len(), 2);
        assert_eq!(page_capped.real_total_pages, 5);
        assert!(page_capped.truncated_pages);
        assert!(!page_capped.truncated_bytes);

        let byte_capped =
            extract_native_pdf_pages_from_bytes(&bytes, "pdf", 50, 120).expect("byte cap");
        assert!(byte_capped.truncated_bytes);
        let total_chars: usize = byte_capped.pages.iter().map(String::len).sum();
        assert!(
            total_chars <= 120,
            "extracted bytes must respect cap: {total_chars}"
        );
    }

    #[test]
    fn xlsx_rejects_spoofed_zip_header_bomb_streams_sparse_sheets_and_reports_sheet_errors() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();

        // 1. Spoofed ZIP header bomb: claim uncompressed_size = 10 bytes in both
        //    Local File Header and Central Directory while DEFLATE expands to 128 KB.
        let spoofed = dir.path().join("spoofed-bomb.xlsx");
        let mut zip_buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(Cursor::new(&mut zip_buf));
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            zip.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
            zip.write_all(&vec![b'A'; 128 * 1024]).unwrap();
            zip.finish().unwrap();
        }
        // Patch the 4-byte uncompressed_size field in LFH (offset 22) and CDH (offset +24 from PK\x01\x02).
        let orig_size = (128u32 * 1024).to_le_bytes();
        let fake_size = 10u32.to_le_bytes();
        assert_eq!(&zip_buf[22..26], &orig_size);
        zip_buf[22..26].copy_from_slice(&fake_size);
        let cd_pos = zip_buf
            .windows(4)
            .position(|w| w == b"PK\x01\x02")
            .expect("central directory header");
        assert_eq!(&zip_buf[cd_pos + 24..cd_pos + 28], &orig_size);
        zip_buf[cd_pos + 24..cd_pos + 28].copy_from_slice(&fake_size);
        std::fs::write(&spoofed, &zip_buf).unwrap();

        let spoof_err = extract_xlsx_text_with_limits(&spoofed, 32 * 1024, 1024 * 1024)
            .expect_err("spoofed-header DEFLATE bomb must be rejected by stream verification");
        let spoof_msg = spoof_err.to_string();
        assert!(
            spoof_msg.contains("uncompressed size exceeds")
                || spoof_msg.contains("larger than its declared uncompressed size"),
            "got: {spoof_msg}"
        );

        // 2. Sparse-coordinate sheet (A1 + CR1000000 + XFD1048576 — up to 17B dense
        //    cells if materialized!) streams cleanly in O(1) memory via `worksheet_cells_reader`.
        let sparse = dir.path().join("sparse.xlsx");
        {
            let f = std::fs::File::create(&sparse).unwrap();
            let mut zip = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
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
            zip.start_file("xl/workbook.xml", opts).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Sparse" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
            )
            .unwrap();
            zip.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#,
            )
            .unwrap();
            zip.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>
  <row r="1"><c r="A1" t="inlineStr"><is><t>StartCell</t></is></c></row>
  <row r="1000000"><c r="CR1000000" t="inlineStr"><is><t>MidSparseCell</t></is></c></row>
  <row r="1048576"><c r="XFD1048576" t="inlineStr"><is><t>FarCornerCell</t></is></c></row>
</sheetData></worksheet>"#,
            )
            .unwrap();
            zip.finish().unwrap();
        }
        let sparse_text = extract_xlsx_text(&sparse).expect("sparse sheet must stream without OOM");
        assert!(sparse_text.contains("StartCell"), "got: {sparse_text}");
        assert!(sparse_text.contains("MidSparseCell"), "got: {sparse_text}");
        assert!(sparse_text.contains("FarCornerCell"), "got: {sparse_text}");

        // 3. Corrupt worksheet XML surfaces an explicit notice instead of silent drop.
        let corrupt_sheet = dir.path().join("corrupt-sheet.xlsx");
        {
            let f = std::fs::File::create(&corrupt_sheet).unwrap();
            let mut zip = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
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
            zip.start_file("xl/workbook.xml", opts).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Broken" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
            )
            .unwrap();
            zip.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#,
            )
            .unwrap();
            zip.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
            zip.write_all(b"<worksheet><sheetData><row><c r=\"A1\"><v>1</v></c><unclosed")
                .unwrap();
            zip.finish().unwrap();
        }
        let corrupt_text = extract_xlsx_text(&corrupt_sheet).expect("corrupt sheet returns notice");
        assert!(
            corrupt_text.contains("[Worksheet could not be"),
            "corrupt worksheet must emit explicit notice, got: {corrupt_text}"
        );
    }

    #[test]
    fn docx_handles_multibyte_utf8_xml_cutoff_and_nested_paragraphs() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Multi-byte UTF-8 character (`°` = 2 bytes, `😀` = 4 bytes) straddling max_xml_bytes
        //    must truncate cleanly with DOCX_TRUNCATION_NOTICE instead of failing UTF-8 decoding.
        let utf8_doc = dir.path().join("utf8-cutoff.docx");
        let xml = "<w:document><w:body><w:p><w:r><w:t>Temp 38.5°C 😀 follow-up required</w:t></w:r></w:p></w:body></w:document>";
        let degree_offset = xml.find('°').expect("degree symbol") as u64;
        write_synthetic_docx(&utf8_doc, xml.as_bytes());

        // Cut right in the middle of the 2-byte `°` sequence (degree_offset + 1).
        let extracted = extract_docx_text_with_limits(&utf8_doc, degree_offset + 1, 1024 * 1024)
            .expect("mid-codepoint cutoff must NOT fail UTF-8 decoding");
        assert!(extracted.contains("Temp 38.5"), "got: {extracted:?}");
        assert!(
            extracted.contains(DOCX_TRUNCATION_NOTICE),
            "expected truncation notice, got: {extracted:?}"
        );

        // 2. Nested `<w:p>` (Word text box inside outer paragraph) must NOT drop
        //    outer paragraph tabs/breaks/trailing newline.
        let nested_doc = dir.path().join("nested-p.docx");
        write_synthetic_docx(
            &nested_doc,
            b"<w:document><w:body>\
              <w:p><w:r><w:t>OuterStart</w:t></w:r>\
              <w:txbxContent><w:p><w:r><w:t>BoxText</w:t></w:r></w:p></w:txbxContent>\
              <w:r><w:tab/><w:t>OuterAfterTab</w:t><w:br/><w:t>OuterAfterBr</w:t></w:r></w:p>\
              <w:p><w:r><w:t>NextPara</w:t></w:r></w:p>\
              </w:body></w:document>",
        );
        let nested = extract_docx_text(&nested_doc).expect("nested paragraphs");
        assert!(
            nested.contains("\tOuterAfterTab\nOuterAfterBr\nNextPara"),
            "nested </w:p> must not clear outer paragraph depth, got: {nested:?}"
        );
    }

    #[tokio::test]
    async fn multipage_tiff_mid_document_decode_failure_emits_inline_notice() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mid-corrupt.tiff");
        let mut raw = tiff_pages::tests::build_synthetic_multipage_rgb_tiff(3);
        raw.truncate(raw.len() / 2);
        std::fs::write(&path, raw).unwrap();

        let mock = ScriptedVisionProvider::ok_responses(["Fax page 1 ok"]);
        let provider: Arc<dyn AiProvider> = mock.clone();
        let results = extract_text(&[path.to_string_lossy().into_owned()], "glm-ocr", provider)
            .await
            .expect("mid-corrupt TIFF returns partial result with inline notice");

        assert_eq!(results.len(), 1);
        assert!(results[0].error.is_none());
        assert_eq!(results[0].page_count, 1);
        assert!(results[0].text.contains("--- Page 1 ---\nFax page 1 ok"));
        assert!(
            results[0]
                .text
                .contains("--- Page 2 ---\n[Page could not be decoded for OCR.]"),
            "mid-document decode failure must surface inline notice, got: {}",
            results[0].text
        );
    }

    #[tokio::test]
    async fn digital_pdf_skips_lazy_pdfium_init_while_scanned_pdf_invokes_it() {
        let dir = tempfile::tempdir().unwrap();
        let digital = dir.path().join("digital.pdf");
        write_multipage_text_pdf(
            &digital,
            &[
                "Complete digital lab summary with plenty of clinical text exceeding fifty characters.",
            ],
        );
        let scanned = dir.path().join("scanned.pdf");
        write_multipage_text_pdf(&scanned, &[""]);

        let digital_renderer = MockPdfRenderer::fixed(1);
        let res_digital = process_pdf_file(
            &digital,
            "digital.pdf".into(),
            digital.to_string_lossy().into_owned(),
            "unused",
            &(Arc::new(NullProvider) as Arc<dyn AiProvider>),
            MAX_PDF_OCR_PAGES,
            digital_renderer.clone(),
        )
        .await
        .unwrap();
        assert!(res_digital.error.is_none());
        assert_eq!(
            digital_renderer.ensure_ready_count(),
            0,
            "digital-only PDF must NEVER trigger pdfium init/download"
        );

        let scanned_renderer = MockPdfRenderer::fixed(1);
        let mock = ScriptedVisionProvider::ok_responses(["Scanned body"]);
        let res_scanned = process_pdf_file(
            &scanned,
            "scanned.pdf".into(),
            scanned.to_string_lossy().into_owned(),
            "glm-ocr",
            &(mock as Arc<dyn AiProvider>),
            MAX_PDF_OCR_PAGES,
            scanned_renderer.clone(),
        )
        .await
        .unwrap();
        assert!(res_scanned.error.is_none());
        assert_eq!(
            scanned_renderer.ensure_ready_count(),
            1,
            "scanned PDF must lazily invoke pdfium init once"
        );
    }

    #[tokio::test]
    async fn concurrent_pdfium_cache_verification_preserves_receipts() {
        let data_dir = tempfile::tempdir().unwrap();
        let pdfium_dir = install_synthetic_pdfium(data_dir.path(), b"authentic-pdfium-library");

        let d1 = data_dir.path().to_path_buf();
        let d2 = data_dir.path().to_path_buf();
        let (r1, r2) = tokio::join!(ensure_pdfium_available(&d1), ensure_pdfium_available(&d2));
        assert_eq!(r1.expect("caller 1 ok"), pdfium_dir);
        assert_eq!(r2.expect("caller 2 ok"), pdfium_dir);
        assert!(pdfium_dir.join(PDFIUM_VERSION_FILE).exists());
        assert!(pdfium_dir.join(PDFIUM_INTEGRITY_FILE).exists());
        assert!(verify_pdfium_dir(&pdfium_dir).is_ok());
    }

    #[tokio::test]
    async fn cancellation_aborts_ocr_batch_and_multipage_pdf_promptly() {
        let dir = tempfile::tempdir().unwrap();
        let f1 = dir.path().join("a.txt");
        let f2 = dir.path().join("b.txt");
        std::fs::write(&f1, "Note A").unwrap();
        std::fs::write(&f2, "Note B").unwrap();

        // 1. Pre-cancelled token short-circuits before reading any file.
        let cancel = CancellationToken::new();
        cancel.cancel();
        let err = extract_text_cancellable(
            &[
                f1.to_string_lossy().into_owned(),
                f2.to_string_lossy().into_owned(),
            ],
            "glm-ocr",
            Arc::new(NullProvider),
            None,
            Some(cancel),
        )
        .await
        .expect_err("pre-cancelled batch must return OcrError::Cancelled");
        assert!(matches!(err, OcrError::Cancelled), "got: {err:?}");

        // 2. Multi-page scanned PDF cancelled after page 1 stops before rendering page 2.
        struct CancellingProvider {
            token: CancellationToken,
            calls: Mutex<usize>,
        }
        #[async_trait::async_trait]
        impl AiProvider for CancellingProvider {
            fn name(&self) -> &str {
                "cancelling-mock"
            }
            async fn available_models(&self) -> AppResult<Vec<ModelInfo>> {
                Ok(vec![])
            }
            async fn complete(&self, _req: CompletionRequest) -> AppResult<CompletionResponse> {
                *self.calls.lock().unwrap() += 1;
                self.token.cancel();
                Ok(CompletionResponse {
                    content: "Page 1 OCR".into(),
                    model: "mock".into(),
                    usage: medical_core::types::ai::UsageInfo::default(),
                    tool_calls: vec![],
                    finish_reason: None,
                })
            }
            async fn complete_stream(
                &self,
                _req: CompletionRequest,
            ) -> AppResult<Box<dyn Stream<Item = AppResult<StreamChunk>> + Send + Unpin>>
            {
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

        let pdf_path = dir.path().join("five-scanned.pdf");
        write_multipage_text_pdf(&pdf_path, &["", "", "", "", ""]);
        let mid_cancel = CancellationToken::new();
        let cancelling_provider = Arc::new(CancellingProvider {
            token: mid_cancel.clone(),
            calls: Mutex::new(0),
        });
        let renderer = MockPdfRenderer::fixed(5);
        let pdf_err = process_pdf_file_cancellable(
            &pdf_path,
            "five-scanned.pdf".into(),
            pdf_path.to_string_lossy().into_owned(),
            "glm-ocr",
            &(cancelling_provider.clone() as Arc<dyn AiProvider>),
            MAX_PDF_OCR_PAGES,
            renderer.clone(),
            Some(&mid_cancel),
        )
        .await
        .expect_err("cancelled scanned PDF must return OcrError::Cancelled");
        assert!(matches!(pdf_err, OcrError::Cancelled), "got: {pdf_err:?}");
        assert_eq!(
            renderer.rendered(),
            vec![1],
            "must not render page 2 after cancel"
        );
        assert_eq!(*cancelling_provider.calls.lock().unwrap(), 1);
    }
}
