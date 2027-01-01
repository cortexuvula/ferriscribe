//! Hybrid PDF text extraction + lazy pdfium rasterization for sparse/scanned pages.
//!
//! Digital pages with rich embedded text keep their fast native text without
//! downloading, loading, or invoking pdfium or the vision model. Sparse/scanned
//! pages (empty scans, 1-line fax headers, EHR watermarks, or pages whose
//! native font/CMap/MediaBox failed pre-validation or extraction) are rendered
//! lazily one page at a time via [`PdfPageRenderer`] from a single shared
//! `Arc<[u8]>` PDF buffer, OCR'd, and dropped before rendering the next page.
//!
//! **Release panic-abort hardening:** Every page's dictionary, inherited
//! `MediaBox`, optional `ArtBox`, and indirect references are pre-validated
//! BEFORE invoking `pdf-extract` so missing/malformed `MediaBox` or dangling
//! references route cleanly to pdfium OCR without ever tripping `pdf-extract`'s
//! `.unwrap()`/`.expect()` panics under `[profile.release] panic = "abort"`.
//!
//! **HIPAA note:** Logs carry only static file-type labels, static error
//! categories, page counts, and character counts — never file paths, patient
//! filenames, extracted content, or raw parser error strings.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use medical_core::traits::ai_provider::AiProvider;
use tokio_util::sync::CancellationToken;

use super::pdfium::{PDFIUM_UNAVAILABLE_MSG, PdfPageRenderer};
use super::{
    MAX_OCR_FILE_BYTES, OcrError, OcrPageResult, ocr_error_category, ocr_image_bytes_cancellable,
    read_file_bounded_nofollow,
};

/// Minimum non-whitespace characters a PDF page's embedded text layer must
/// contain to be treated as complete native digital text. Pages below this
/// threshold (empty scans, 1-line fax headers, EHR watermarks, bare page
/// numbers) are rasterized and OCR'd via pdfium.
pub(super) const MIN_NATIVE_PDF_PAGE_CHARS: usize = 50;

/// Maximum number of pages extracted natively from a single PDF. Bounds work
/// against hostile 50,000-page PDF trees while comfortably covering large
/// multi-hundred-page clinical charts.
pub(super) const MAX_NATIVE_PDF_PAGES: usize = 500;

/// Maximum total bytes of native text extracted from a single PDF before
/// truncating with a user-visible notice (4 MiB). Guards against FlateDecode
/// text-bomb PDFs whose compressed size fits under [`MAX_OCR_FILE_BYTES`].
pub(super) const MAX_NATIVE_PDF_TEXT_BYTES: usize = 4 * 1024 * 1024;

/// Maximum `/Parent` hops when walking inherited PDF page attributes.
const MAX_PDF_PARENT_DEPTH: usize = 64;

/// Count non-whitespace characters in a page's extracted text.
fn non_whitespace_char_count(text: &str) -> usize {
    text.chars().filter(|c| !c.is_whitespace()).count()
}

/// Whether a single PDF page's native extracted text is too sparse to trust
/// as complete digital text (e.g. blank scan, 1-line fax header, EHR watermark).
pub(super) fn page_needs_ocr(native_text: &str) -> bool {
    non_whitespace_char_count(native_text) < MIN_NATIVE_PDF_PAGE_CHARS
}

/// Classify a pdfium renderer error string into a static PHI-safe log category.
fn pdfium_reason_kind(msg: &str) -> &'static str {
    if msg == PDFIUM_UNAVAILABLE_MSG {
        "pdfium_unavailable"
    } else {
        "pdfium_render_failed"
    }
}

/// Format a native PDF extraction truncation notice when either the byte
/// budget (`MAX_NATIVE_PDF_TEXT_BYTES`) or page budget (`MAX_NATIVE_PDF_PAGES`)
/// was exceeded.
fn format_native_truncation_notice(
    truncated_bytes: bool,
    truncated_pages: bool,
    extracted_pages: usize,
    total_doc_pages: usize,
) -> Option<String> {
    if truncated_bytes {
        Some("[Truncated: native PDF text exceeded the extraction limit.]".to_string())
    } else if truncated_pages {
        Some(format!(
            "[Truncated: only the first {extracted_pages} of {total_doc_pages} pages were extracted.]"
        ))
    } else {
        None
    }
}

/// Format an OCR page-cap truncation notice, distinguishing clean caps
/// (`succeeded == attempted`) from batches where earlier pages failed OCR.
pub(super) fn format_ocr_truncation_notice(
    succeeded: usize,
    attempted: usize,
    total: usize,
    scanned_only: bool,
) -> String {
    let noun = if scanned_only {
        "scanned pages"
    } else {
        "pages"
    };
    if succeeded == attempted {
        format!("[Truncated: only the first {attempted} of {total} {noun} were OCR'd.]")
    } else {
        format!(
            "[Truncated: attempted the first {attempted} of {total} {noun} ({succeeded} succeeded).]"
        )
    }
}

/// Extract embedded text from a PDF using `pdf-extract` (test-only helper).
#[cfg(test)]
pub(super) fn extract_pdf_text(path: &Path) -> Result<String, OcrError> {
    let bytes = read_file_bounded_nofollow(path, MAX_OCR_FILE_BYTES)?;
    let text = pdf_extract::extract_text_from_mem(&bytes)
        .map_err(|e| OcrError::PdfExtraction(e.to_string()))?;
    Ok(text.trim().to_string())
}

/// Safely dereference an optional indirect `Object::Reference` without
/// panicking (unlike `pdf-extract`'s `maybe_deref`, which `.expect()`s).
fn safe_deref<'a>(
    doc: &'a pdf_extract::Document,
    obj: &'a pdf_extract::Object,
) -> Option<&'a pdf_extract::Object> {
    match obj {
        pdf_extract::Object::Reference(id) => doc.get_object(*id).ok(),
        other => Some(other),
    }
}

/// Check that a PDF array has at least 4 elements and every element is a
/// direct numeric object (`Integer` or `Real`), matching `pdf-extract`'s
/// `FromObj for Vec<f64>` which panics on non-numeric elements or short boxes.
fn is_valid_pdf_box_array(arr: &[pdf_extract::Object]) -> bool {
    arr.len() >= 4
        && arr.iter().all(|item| {
            matches!(
                item,
                pdf_extract::Object::Integer(_) | pdf_extract::Object::Real(_)
            )
        })
}

/// Pre-validate a PDF page object BEFORE calling `pdf-extract`'s
/// `output_doc` / `output_doc_page`, guaranteeing `output_doc_inner` cannot
/// panic under `[profile.release] panic = "abort"` due to:
/// - missing/non-dict page object (`doc.get_object(id).unwrap().as_dict().unwrap()`)
/// - missing, dangling, non-array, short, or non-numeric inherited `MediaBox`
/// - dangling, short, or non-numeric `ArtBox`
/// - dangling indirect reference in inherited `Resources`
/// - `/Parent` reference cycles
pub(super) fn validate_pdf_page_for_extract(
    doc: &pdf_extract::Document,
    object_id: pdf_extract::ObjectId,
) -> bool {
    let Ok(page_obj) = doc.get_object(object_id) else {
        return false;
    };
    let Ok(page_dict) = page_obj.as_dict() else {
        return false;
    };

    // Validate optional ArtBox on the page dictionary.
    if let Ok(art_raw) = page_dict.get(b"ArtBox") {
        let Some(art_obj) = safe_deref(doc, art_raw) else {
            return false;
        };
        if let Ok(arr) = art_obj.as_array()
            && !is_valid_pdf_box_array(arr)
        {
            return false;
        }
    }

    // Walk the `/Parent` chain (cycle-guarded) to confirm an inherited valid
    // `MediaBox` exists and no inherited `Resources` / `MediaBox` holds a
    // dangling reference that would panic `maybe_deref`.
    let mut visited = HashSet::new();
    visited.insert(object_id);
    let mut current = page_dict;
    let mut found_mediabox = false;
    let mut found_resources = false;

    for _ in 0..=MAX_PDF_PARENT_DEPTH {
        if !found_resources && let Ok(res_raw) = current.get(b"Resources") {
            if safe_deref(doc, res_raw).is_none() {
                return false;
            }
            if safe_deref(doc, res_raw)
                .and_then(|o| o.as_dict().ok())
                .is_some()
            {
                found_resources = true;
            }
        }

        if !found_mediabox && let Ok(mb_raw) = current.get(b"MediaBox") {
            let Some(mb_obj) = safe_deref(doc, mb_raw) else {
                return false;
            };
            if let Ok(arr) = mb_obj.as_array() {
                if !is_valid_pdf_box_array(arr) {
                    return false;
                }
                found_mediabox = true;
            }
        }

        if found_mediabox && found_resources {
            return true;
        }

        let next_parent = match current.get(b"Parent") {
            Ok(parent_obj) => match parent_obj.as_reference() {
                Ok(parent_id) => {
                    if !visited.insert(parent_id) {
                        // Cycle in `/Parent` chain would recurse forever in `get_inherited`.
                        return false;
                    }
                    doc.get_dictionary(parent_id).ok()
                }
                Err(_) => None,
            },
            Err(_) => None,
        };

        match next_parent {
            Some(parent_dict) => current = parent_dict,
            None => break,
        }
    }

    found_mediabox
}

/// Shared bounded byte budget for `PlainTextOutput` across pages.
struct BoundedTextState {
    current: String,
    total_bytes: usize,
    max_bytes: usize,
    truncated_bytes: bool,
}

struct SharedTextWriter(Rc<RefCell<BoundedTextState>>);

impl std::fmt::Write for SharedTextWriter {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let mut st = self.0.borrow_mut();
        if st.total_bytes.saturating_add(s.len()) > st.max_bytes {
            st.truncated_bytes = true;
            return Err(std::fmt::Error);
        }
        st.current.push_str(s);
        st.total_bytes += s.len();
        Ok(())
    }
}

impl pdf_extract::ConvertToFmt for SharedTextWriter {
    type Writer = Self;

    fn convert(self) -> Self::Writer {
        self
    }
}

/// `OutputDev` that collects per-page native text in a single O(N) pass of
/// `pdf_extract::output_doc`, enforcing both page and byte limits cleanly.
///
/// Stops inside [`Self::end_page`] the instant `max_pages` pages have been
/// collected so `pdf_extract::output_doc` NEVER touches page `max_pages + 1`,
/// which was not pre-validated by [`validate_pdf_page_for_extract`] and could
/// otherwise trigger a panic-abort on malformed trailing pages.
struct PerPageBoundedOutput {
    inner: pdf_extract::PlainTextOutput<SharedTextWriter>,
    state: Rc<RefCell<BoundedTextState>>,
    pages: Vec<String>,
    max_pages: usize,
    reached_page_cap: bool,
}

impl PerPageBoundedOutput {
    fn new(max_pages: usize, max_bytes: usize) -> Self {
        let state = Rc::new(RefCell::new(BoundedTextState {
            current: String::new(),
            total_bytes: 0,
            max_bytes,
            truncated_bytes: false,
        }));
        let inner = pdf_extract::PlainTextOutput::new(SharedTextWriter(Rc::clone(&state)));
        Self {
            inner,
            state,
            pages: Vec::new(),
            max_pages,
            reached_page_cap: false,
        }
    }
}

impl pdf_extract::OutputDev for PerPageBoundedOutput {
    fn begin_page(
        &mut self,
        page_num: u32,
        media_box: &pdf_extract::MediaBox,
        art_box: Option<(f64, f64, f64, f64)>,
    ) -> Result<(), pdf_extract::OutputError> {
        if self.pages.len() >= self.max_pages {
            self.reached_page_cap = true;
            return Err(pdf_extract::OutputError::FormatError(std::fmt::Error));
        }
        self.state.borrow_mut().current.clear();
        self.inner = pdf_extract::PlainTextOutput::new(SharedTextWriter(Rc::clone(&self.state)));
        self.inner.begin_page(page_num, media_box, art_box)
    }

    fn end_page(&mut self) -> Result<(), pdf_extract::OutputError> {
        self.inner.end_page()?;
        let page_text = std::mem::take(&mut self.state.borrow_mut().current);
        self.pages.push(page_text.trim().to_string());
        if self.pages.len() >= self.max_pages {
            self.reached_page_cap = true;
            return Err(pdf_extract::OutputError::FormatError(std::fmt::Error));
        }
        Ok(())
    }

    fn output_character(
        &mut self,
        trm: &pdf_extract::Transform,
        width: f64,
        spacing: f64,
        font_size: f64,
        char: &str,
    ) -> Result<(), pdf_extract::OutputError> {
        self.inner
            .output_character(trm, width, spacing, font_size, char)
    }

    fn begin_word(&mut self) -> Result<(), pdf_extract::OutputError> {
        self.inner.begin_word()
    }

    fn end_word(&mut self) -> Result<(), pdf_extract::OutputError> {
        self.inner.end_word()
    }

    fn end_line(&mut self) -> Result<(), pdf_extract::OutputError> {
        self.inner.end_line()
    }
}

pub(super) struct NativePdfExtraction {
    pub(super) pages: Vec<String>,
    pub(super) real_total_pages: usize,
    pub(super) truncated_pages: bool,
    pub(super) truncated_bytes: bool,
    pub(super) partial_last_page: bool,
}

/// Extract native text per page from already-read in-memory PDF bytes.
///
/// - Fetches `doc.get_pages()` ONCE and caps native inspection at
///   `max_native_pages` / `max_native_bytes`.
/// - Pre-validates every page via [`validate_pdf_page_for_extract`] so
///   malformed pages (missing `MediaBox`, dangling refs, `/Parent` cycles) are
///   NEVER handed to `pdf-extract` (preventing `panic = "abort"` crashes in
///   release builds) and instead route cleanly to pdfium OCR.
/// - Uses a single O(N) `pdf_extract::output_doc` pass whenever all capped
///   pages pass pre-validation, falling back to per-page isolation only for
///   documents with malformed pages or mid-stream font/CMap errors.
pub(super) fn extract_native_pdf_pages_from_bytes(
    bytes: &[u8],
    file_ext: &'static str,
    max_native_pages: usize,
    max_native_bytes: usize,
) -> Result<NativePdfExtraction, OcrError> {
    let mut doc = pdf_extract::Document::load_mem(bytes)
        .map_err(|e| OcrError::PdfExtraction(e.to_string()))?;
    if doc.is_encrypted() {
        doc.decrypt("")
            .map_err(|e| OcrError::PdfExtraction(e.to_string()))?;
    }

    let page_map = doc.get_pages();
    let real_total_pages = page_map.len();
    if real_total_pages == 0 {
        return Ok(NativePdfExtraction {
            pages: Vec::new(),
            real_total_pages: 0,
            truncated_pages: false,
            truncated_bytes: false,
            partial_last_page: false,
        });
    }

    let capped_pages = real_total_pages.min(max_native_pages);
    let truncated_pages = real_total_pages > capped_pages;
    if capped_pages == 0 {
        return Ok(NativePdfExtraction {
            pages: Vec::new(),
            real_total_pages,
            truncated_pages,
            truncated_bytes: false,
            partial_last_page: false,
        });
    }

    let valid_flags: Vec<bool> = (1..=(capped_pages as u32))
        .map(|page_num| {
            page_map
                .get(&page_num)
                .is_some_and(|&obj_id| validate_pdf_page_for_extract(&doc, obj_id))
        })
        .collect();

    let all_valid = valid_flags.iter().all(|&v| v);
    let mut pages: Vec<String> = Vec::with_capacity(capped_pages);
    let mut failed_pages = 0usize;
    let mut truncated_bytes = false;
    let mut partial_last_page = false;
    let mut next_start_idx = 0usize;

    // Fast O(N) path: single `output_doc` walk when every capped page passed
    // pre-validation (avoids O(N²) `doc.get_pages()` calls inside `output_doc_page`).
    if all_valid {
        let mut dev = PerPageBoundedOutput::new(capped_pages, max_native_bytes);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pdf_extract::output_doc(&doc, &mut dev)
        }));
        let hit_bytes = dev.state.borrow().truncated_bytes;
        let hit_page_cap = dev.reached_page_cap;
        pages = dev.pages;

        if hit_bytes {
            truncated_bytes = true;
            let partial = std::mem::take(&mut dev.state.borrow_mut().current);
            let trimmed = partial.trim().to_string();
            if !trimmed.is_empty() && pages.len() < capped_pages {
                pages.push(trimmed);
                partial_last_page = true;
            }
            next_start_idx = capped_pages;
        } else if hit_page_cap {
            next_start_idx = capped_pages;
        } else {
            match outcome {
                Ok(Ok(())) => {
                    next_start_idx = capped_pages;
                }
                Ok(Err(_)) | Err(_) => {
                    // Page at `pages.len()` failed mid-stream; isolate it and
                    // recover any remaining pages individually.
                    if pages.len() < capped_pages {
                        failed_pages += 1;
                        pages.push(String::new());
                    }
                    next_start_idx = pages.len();
                }
            }
        }
    }

    // Isolated per-page path for documents with pre-validation failures or a
    // mid-stream error from the fast pass above.
    if next_start_idx < capped_pages {
        let used_bytes: usize = pages.iter().map(String::len).sum();
        let state = Rc::new(RefCell::new(BoundedTextState {
            current: String::new(),
            total_bytes: used_bytes,
            max_bytes: max_native_bytes,
            truncated_bytes: false,
        }));

        for (idx, &is_valid) in valid_flags.iter().enumerate().skip(next_start_idx) {
            if !is_valid {
                failed_pages += 1;
                pages.push(String::new());
                continue;
            }
            if state.borrow().truncated_bytes {
                truncated_bytes = true;
                break;
            }
            state.borrow_mut().current.clear();
            let page_num = (idx + 1) as u32;
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut output =
                    pdf_extract::PlainTextOutput::new(SharedTextWriter(Rc::clone(&state)));
                pdf_extract::output_doc_page(&doc, &mut output, page_num)
            }));
            if state.borrow().truncated_bytes {
                truncated_bytes = true;
                let partial = std::mem::take(&mut state.borrow_mut().current);
                let trimmed = partial.trim().to_string();
                if !trimmed.is_empty() {
                    pages.push(trimmed);
                    partial_last_page = true;
                }
                break;
            }
            match outcome {
                Ok(Ok(())) => {
                    let page_text = std::mem::take(&mut state.borrow_mut().current);
                    pages.push(page_text.trim().to_string());
                }
                Ok(Err(_)) | Err(_) => {
                    failed_pages += 1;
                    pages.push(String::new());
                }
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

    Ok(NativePdfExtraction {
        pages,
        real_total_pages,
        truncated_pages,
        truncated_bytes,
        partial_last_page,
    })
}

/// Render a single page off the Tokio async runtime using `renderer` over the
/// already-loaded `pdf_bytes` buffer (zero disk re-reads).
async fn render_page_blocking(
    renderer: &Arc<dyn PdfPageRenderer>,
    pdf_bytes: &Arc<[u8]>,
    page_num: usize,
) -> Result<Result<Option<Vec<u8>>, String>, tokio::task::JoinError> {
    let renderer = Arc::clone(renderer);
    let pdf_bytes = Arc::clone(pdf_bytes);
    tokio::task::spawn_blocking(move || renderer.render_page(&pdf_bytes, page_num)).await
}

/// Process a single PDF file using per-page text extraction + lazy selective
/// pdfium rasterization for sparse/scanned pages.
///
/// - Reads the PDF file ONCE via `O_NOFOLLOW` + bounded read into `Arc<[u8]>`.
/// - Completely text-rich digital PDFs return immediately without calling
///   `renderer.ensure_ready()`, loading pdfium, or calling the vision provider.
/// - Sparse/scanned pages initialize pdfium lazily and are rendered one page
///   at a time (dropping each PNG immediately after OCR), capped at
///   `max_ocr_pages`.
/// - `OcrError::EndpointOffline` and `OcrError::Cancelled` short-circuit
///   immediately without rendering or OCR'ing remaining pages.
/// - Failed pages do NOT increment `page_count` or `ocr_done`.
#[cfg(test)]
pub(super) async fn process_pdf_file(
    path: &Path,
    filename: String,
    path_str: String,
    ocr_model: &str,
    provider: &Arc<dyn AiProvider>,
    max_ocr_pages: usize,
    renderer: Arc<dyn PdfPageRenderer>,
) -> Result<OcrPageResult, OcrError> {
    process_pdf_file_cancellable(
        path,
        filename,
        path_str,
        ocr_model,
        provider,
        max_ocr_pages,
        renderer,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn process_pdf_file_cancellable(
    path: &Path,
    filename: String,
    path_str: String,
    ocr_model: &str,
    provider: &Arc<dyn AiProvider>,
    max_ocr_pages: usize,
    renderer: Arc<dyn PdfPageRenderer>,
    cancel: Option<&CancellationToken>,
) -> Result<OcrPageResult, OcrError> {
    process_pdf_file_with_limits(
        path,
        filename,
        path_str,
        ocr_model,
        provider,
        max_ocr_pages,
        MAX_NATIVE_PDF_PAGES,
        MAX_NATIVE_PDF_TEXT_BYTES,
        renderer,
        cancel,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn process_pdf_file_with_limits(
    path: &Path,
    filename: String,
    path_str: String,
    ocr_model: &str,
    provider: &Arc<dyn AiProvider>,
    max_ocr_pages: usize,
    max_native_pages: usize,
    max_native_bytes: usize,
    renderer: Arc<dyn PdfPageRenderer>,
    cancel: Option<&CancellationToken>,
) -> Result<OcrPageResult, OcrError> {
    let file_ext = "pdf";
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(OcrError::Cancelled);
    }

    let path_buf = path.to_path_buf();
    let extracted = tokio::task::spawn_blocking(move || {
        let raw = read_file_bounded_nofollow(&path_buf, MAX_OCR_FILE_BYTES)?;
        let pdf_bytes: Arc<[u8]> = Arc::from(raw);
        let native_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            extract_native_pdf_pages_from_bytes(
                &pdf_bytes,
                file_ext,
                max_native_pages,
                max_native_bytes,
            )
        }));
        Ok::<_, OcrError>((pdf_bytes, native_res))
    })
    .await;

    let (pdf_bytes, native) = match extracted {
        Ok(Ok((pdf_bytes, Ok(Ok(native))))) => (pdf_bytes, native),
        Ok(Err(e)) | Ok(Ok((_, Ok(Err(e))))) => {
            let err_str = e.to_string();
            let is_password = err_str.to_lowercase().contains("password")
                || err_str.to_lowercase().contains("encrypt");
            let msg = if is_password {
                "This PDF is password-protected. Remove the password and retry.".to_string()
            } else {
                format!("PDF could not be parsed: {err_str}")
            };
            tracing::warn!(
                file_ext = %file_ext,
                error_kind = if is_password { "pdf_password_protected" } else { ocr_error_category(&e) },
                "OCR: PDF extraction failed"
            );
            return Ok(OcrPageResult::err(filename, path_str, msg));
        }
        Ok(Ok((_, Err(_)))) => {
            tracing::warn!(file_ext = %file_ext, "OCR: PDF parser panicked (corrupt file)");
            return Ok(OcrPageResult::err(
                filename,
                path_str,
                "PDF appears to be corrupt or malformed.",
            ));
        }
        Err(e) => {
            tracing::warn!(
                file_ext = %file_ext,
                is_panic = e.is_panic(),
                "OCR: PDF extraction task failed"
            );
            return Ok(OcrPageResult::err(
                filename,
                path_str,
                "PDF processing failed unexpectedly.",
            ));
        }
    };

    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(OcrError::Cancelled);
    }

    let native_pages = native.pages;

    // Case 1: pdf-extract yielded 0 pages (e.g. empty/unextractable page tree) —
    // lazily initialize pdfium and fall back to page-by-page rasterization.
    // Never enter Case 1 when native extraction intentionally stopped at a
    // byte or page budget (e.g. page-1 whitespace bomb or `max_native_pages == 0`).
    if native_pages.is_empty() && !native.truncated_bytes && !native.truncated_pages {
        if max_ocr_pages == 0 {
            return Ok(OcrPageResult::err(
                filename,
                path_str,
                "Could not extract text from any page of this PDF.",
            ));
        }
        tracing::info!(
            file_ext = %file_ext,
            "OCR: PDF yielded 0 native pages — trying pdfium rasterization"
        );
        let _ = renderer.ensure_ready().await;
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(OcrError::Cancelled);
        }

        let renderer_cnt = Arc::clone(&renderer);
        let bytes_cnt = Arc::clone(&pdf_bytes);
        let count_res =
            tokio::task::spawn_blocking(move || renderer_cnt.page_count(&bytes_cnt)).await;

        let total_pages = match count_res {
            Ok(Ok(total)) => total,
            Ok(Err(msg)) => {
                tracing::warn!(
                    file_ext = %file_ext,
                    reason_kind = pdfium_reason_kind(&msg),
                    "OCR: pdfium page count failed"
                );
                return Ok(OcrPageResult::err(filename, path_str, msg));
            }
            Err(e) => {
                tracing::warn!(
                    file_ext = %file_ext,
                    is_panic = e.is_panic(),
                    "OCR: pdfium page count task failed"
                );
                return Ok(OcrPageResult::err(
                    filename,
                    path_str,
                    "PDF rendering task failed unexpectedly.",
                ));
            }
        };

        if total_pages == 0 {
            return Ok(OcrPageResult::err(
                filename,
                path_str,
                "No text found in this PDF.",
            ));
        }

        let target_count = total_pages.min(max_ocr_pages);
        let mut pages: Vec<String> = Vec::with_capacity(target_count + 1);
        let mut ocr_done: usize = 0;

        for page_num in 1..=target_count {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(OcrError::Cancelled);
            }
            match render_page_blocking(&renderer, &pdf_bytes, page_num).await {
                Ok(Ok(Some(png_bytes))) => {
                    let ocr_res =
                        ocr_image_bytes_cancellable(&png_bytes, "png", ocr_model, provider, cancel)
                            .await;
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
                                "OCR: page failed"
                            );
                            pages.push(format!("--- Page {page_num} ---\n[Page OCR failed: {e}]"));
                        }
                    }
                }
                Ok(Ok(None)) => {
                    tracing::warn!(
                        file_ext = %file_ext,
                        page = page_num,
                        "OCR: requested PDF page was not rendered by pdfium"
                    );
                    pages.push(format!(
                        "--- Page {page_num} ---\n[Page could not be rendered for OCR.]"
                    ));
                }
                Ok(Err(msg)) => {
                    tracing::warn!(
                        file_ext = %file_ext,
                        page = page_num,
                        reason_kind = pdfium_reason_kind(&msg),
                        "OCR: pdfium page render failed"
                    );
                    pages.push(format!(
                        "--- Page {page_num} ---\n[Page could not be rendered for OCR.]"
                    ));
                }
                Err(e) => {
                    tracing::warn!(
                        file_ext = %file_ext,
                        page = page_num,
                        is_panic = e.is_panic(),
                        "OCR: pdfium page render task failed"
                    );
                    pages.push(format!(
                        "--- Page {page_num} ---\n[Page could not be rendered for OCR.]"
                    ));
                }
            }
        }

        if ocr_done == 0 {
            return Ok(OcrPageResult::err(
                filename,
                path_str,
                "Could not extract text from any page of this PDF.",
            ));
        }

        if total_pages > target_count {
            pages.push(format_ocr_truncation_notice(
                ocr_done,
                target_count,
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
            "OCR: scanned PDF OCR'd via pdfium"
        );
        return Ok(OcrPageResult::ok(filename, path_str, text, ocr_done));
    }

    // Native extraction hit a byte or page limit before yielding any page
    // (e.g. page-1 whitespace bomb or `max_native_pages == 0`). Surface the
    // native truncation notice directly without initializing pdfium or running
    // vision OCR.
    if native_pages.is_empty() {
        let notice = format_native_truncation_notice(
            native.truncated_bytes,
            native.truncated_pages,
            0,
            native.real_total_pages,
        )
        .unwrap_or_default();
        tracing::info!(
            file_ext = %file_ext,
            pages = 0usize,
            total_pages = native.real_total_pages,
            truncated_bytes = native.truncated_bytes,
            truncated_pages = native.truncated_pages,
            chars = notice.len(),
            "OCR: PDF native extraction hit limit before yielding any pages"
        );
        return Ok(OcrPageResult::ok(filename, path_str, notice, 0));
    }

    let total_pages = native_pages.len();
    let page_is_sparse: Vec<bool> = native_pages
        .iter()
        .enumerate()
        .map(|(idx, t)| {
            // A trailing digital page cut off mid-page by `max_native_bytes`
            // may hold fewer than `MIN_NATIVE_PDF_PAGE_CHARS` non-whitespace
            // chars; never misclassify it as sparse/scanned.
            if native.partial_last_page && idx + 1 == total_pages {
                false
            } else {
                page_needs_ocr(t)
            }
        })
        .collect();
    let total_sparse = page_is_sparse.iter().filter(|&&s| s).count();

    // Case 2: Every page has rich native digital text — fast path, never
    // initializes/loads pdfium or calls the vision model.
    if total_sparse == 0 {
        let mut text = native_pages.join("\n\n");
        if let Some(notice) = format_native_truncation_notice(
            native.truncated_bytes,
            native.truncated_pages,
            total_pages,
            native.real_total_pages,
        ) {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&notice);
        }
        tracing::info!(
            file_ext = %file_ext,
            pages = total_pages,
            chars = text.len(),
            "OCR: PDF native text extracted"
        );
        return Ok(OcrPageResult::ok(filename, path_str, text, total_pages));
    }

    // Case 3: Some or all pages are sparse (scanned, fax-stamped, watermarked,
    // or failed native text pre-validation/extraction).
    let planned_ocr_pages = total_sparse.min(max_ocr_pages);
    let truncated_sparse = total_sparse.saturating_sub(planned_ocr_pages);
    let mut remaining_native_pages = total_pages - total_sparse;

    // If the vision OCR budget is zero, skip pdfium initialization completely
    // and return any native digital pages alongside truncation notices.
    if max_ocr_pages == 0 {
        if remaining_native_pages == 0 {
            return Ok(OcrPageResult::err(
                filename,
                path_str,
                "Could not extract text from any page of this PDF.",
            ));
        }
        let mut output_pages: Vec<String> = Vec::with_capacity(remaining_native_pages + 2);
        let mut included_pages = 0usize;
        for (idx, (native_text, &is_sparse)) in
            native_pages.iter().zip(page_is_sparse.iter()).enumerate()
        {
            if !is_sparse {
                output_pages.push(format!("--- Page {} ---\n{native_text}", idx + 1));
                included_pages += 1;
            }
        }
        if truncated_sparse > 0 {
            output_pages.push(format_ocr_truncation_notice(0, 0, total_sparse, true));
        }
        if let Some(notice) = format_native_truncation_notice(
            native.truncated_bytes,
            native.truncated_pages,
            total_pages,
            native.real_total_pages,
        ) {
            output_pages.push(notice);
        }
        return Ok(OcrPageResult::ok(
            filename,
            path_str,
            output_pages.join("\n\n"),
            included_pages,
        ));
    }

    tracing::info!(
        file_ext = %file_ext,
        total_pages,
        native_pages = remaining_native_pages,
        ocr_pages = planned_ocr_pages,
        "OCR: hybrid/scanned PDF — rasterizing sparse pages lazily via pdfium"
    );

    let _ = renderer.ensure_ready().await;
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(OcrError::Cancelled);
    }

    let renderer_cnt = Arc::clone(&renderer);
    let bytes_cnt = Arc::clone(&pdf_bytes);
    let count_res = tokio::task::spawn_blocking(move || renderer_cnt.page_count(&bytes_cnt)).await;

    let rendered_total_pages = match count_res {
        Ok(Ok(total)) => total,
        Ok(Err(msg)) => {
            let any_native_text = native_pages.iter().any(|p| !p.is_empty());
            if !any_native_text {
                tracing::warn!(
                    file_ext = %file_ext,
                    reason_kind = pdfium_reason_kind(&msg),
                    "OCR: pdfium rasterization failed"
                );
                return Ok(OcrPageResult::err(filename, path_str, msg));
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
                reason_kind = pdfium_reason_kind(&msg),
                "OCR: pdfium unavailable for sparse PDF pages; preserving native text"
            );
            let native_notice = format_native_truncation_notice(
                native.truncated_bytes,
                native.truncated_pages,
                total_pages,
                native.real_total_pages,
            );
            if total_pages == 1 {
                let mut text = format!("{}\n{msg}", native_pages[0]);
                if let Some(notice) = native_notice {
                    text.push_str("\n\n");
                    text.push_str(&notice);
                }
                return Ok(OcrPageResult::ok(filename, path_str, text, 1));
            }
            let mut output_pages = Vec::with_capacity(total_pages + 1);
            let mut recovered_pages = 0usize;
            for (idx, (native_text, &is_sparse)) in
                native_pages.iter().zip(page_is_sparse.iter()).enumerate()
            {
                let page_num = idx + 1;
                if !is_sparse {
                    output_pages.push(format!("--- Page {page_num} ---\n{native_text}"));
                    recovered_pages += 1;
                } else if native_text.is_empty() {
                    output_pages.push(format!("--- Page {page_num} ---\n{msg}"));
                } else {
                    output_pages.push(format!("--- Page {page_num} ---\n{native_text}\n{msg}"));
                    recovered_pages += 1;
                }
            }
            if let Some(notice) = native_notice {
                output_pages.push(notice);
            }
            return Ok(OcrPageResult::ok(
                filename,
                path_str,
                output_pages.join("\n\n"),
                recovered_pages,
            ));
        }
        Err(e) => {
            tracing::warn!(
                file_ext = %file_ext,
                is_panic = e.is_panic(),
                "OCR: pdfium page count task failed"
            );
            return Ok(OcrPageResult::err(
                filename,
                path_str,
                "PDF rendering task failed unexpectedly.",
            ));
        }
    };

    // #87.3 defense-in-depth: ONLY recover trailing pages via pdfium when
    // native extraction did NOT intentionally stop at `max_native_pages` or
    // `max_native_bytes` — otherwise pages past the 500-page or 4 MiB cap
    // would overflow into vision OCR. Even when recovering missed pages,
    // bound total pages to `max_native_pages` and OCR attempts to `max_ocr_pages`.
    let (eligible_extra, extra_truncated_by_native_cap) =
        if !native.truncated_pages && !native.truncated_bytes && rendered_total_pages > total_pages
        {
            let bounded_rendered_total = rendered_total_pages.min(max_native_pages);
            let eligible = bounded_rendered_total.saturating_sub(total_pages);
            let over_native_cap = rendered_total_pages.saturating_sub(bounded_rendered_total);
            (eligible, over_native_cap)
        } else {
            (0, 0)
        };

    let remaining_ocr_after_native = max_ocr_pages.saturating_sub(planned_ocr_pages);
    let extra_to_ocr = eligible_extra.min(remaining_ocr_after_native);
    let cap_skipped_extra = eligible_extra.saturating_sub(extra_to_ocr);

    // Strictly bound output capacity to the pages that can actually be emitted
    // (never `rendered_total_pages`, which could be 50,000+ on hostile PDFs).
    let output_cap = remaining_native_pages
        .saturating_add(planned_ocr_pages)
        .saturating_add(extra_to_ocr)
        .saturating_add(2);
    let mut output_pages: Vec<String> = Vec::with_capacity(output_cap);
    let mut included_pages: usize = 0;
    let mut ocr_done: usize = 0;
    let mut ocr_attempted: usize = 0;

    for (idx, (native_text, &is_sparse)) in
        native_pages.iter().zip(page_is_sparse.iter()).enumerate()
    {
        let page_num = idx + 1;
        if !is_sparse {
            output_pages.push(format!("--- Page {page_num} ---\n{native_text}"));
            included_pages += 1;
            remaining_native_pages -= 1;
        } else if ocr_attempted < max_ocr_pages {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(OcrError::Cancelled);
            }
            ocr_attempted += 1;
            match render_page_blocking(&renderer, &pdf_bytes, page_num).await {
                Ok(Ok(Some(png_bytes))) => {
                    let ocr_res =
                        ocr_image_bytes_cancellable(&png_bytes, "png", ocr_model, provider, cancel)
                            .await;
                    drop(png_bytes);
                    match ocr_res {
                        Ok(t) if !t.is_empty() => {
                            output_pages.push(format!("--- Page {page_num} ---\n{t}"));
                            included_pages += 1;
                            ocr_done += 1;
                        }
                        Ok(_) if !native_text.is_empty() => {
                            output_pages.push(format!("--- Page {page_num} ---\n{native_text}"));
                            included_pages += 1;
                            ocr_done += 1;
                        }
                        Ok(_) => {
                            output_pages.push(format!(
                                "--- Page {page_num} ---\n[No text detected on this page.]"
                            ));
                            included_pages += 1;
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
                                "OCR: page failed"
                            );
                            let page_text = if !native_text.is_empty() {
                                format!("{native_text}\n[Page OCR failed: {e}]")
                            } else {
                                format!("[Page OCR failed: {e}]")
                            };
                            output_pages.push(format!("--- Page {page_num} ---\n{page_text}"));
                            // Failed OCR page must NOT increment `included_pages` or `ocr_done`.
                        }
                    }
                }
                Ok(Ok(None)) => {
                    // #87.9: requested non-truncated page absent from pdfium
                    // output — emit a page-level fallback notice preserving any
                    // native text, without inflating succeeded `included_pages`.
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
                }
                Ok(Err(msg)) => {
                    tracing::warn!(
                        file_ext = %file_ext,
                        page = page_num,
                        reason_kind = pdfium_reason_kind(&msg),
                        "OCR: pdfium page render failed"
                    );
                    let notice = "[Page could not be rendered for OCR.]";
                    let page_text = if !native_text.is_empty() {
                        format!("{native_text}\n{notice}")
                    } else {
                        notice.to_string()
                    };
                    output_pages.push(format!("--- Page {page_num} ---\n{page_text}"));
                }
                Err(e) => {
                    tracing::warn!(
                        file_ext = %file_ext,
                        page = page_num,
                        is_panic = e.is_panic(),
                        "OCR: pdfium page render task failed"
                    );
                    let notice = "[Page could not be rendered for OCR.]";
                    let page_text = if !native_text.is_empty() {
                        format!("{native_text}\n{notice}")
                    } else {
                        notice.to_string()
                    };
                    output_pages.push(format!("--- Page {page_num} ---\n{page_text}"));
                }
            }
        }
        // Early stop: once we have reached `max_ocr_pages` AND no native
        // digital pages remain, break immediately without touching pages 51..N.
        if ocr_attempted >= max_ocr_pages && remaining_native_pages == 0 {
            break;
        }
    }

    // Lazily OCR eligible trailing pages discovered by pdfium beyond what the
    // native parser saw, stopping immediately once `extra_to_ocr` is exhausted.
    for page_num in (total_pages + 1)..=(total_pages + extra_to_ocr) {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(OcrError::Cancelled);
        }
        ocr_attempted += 1;
        match render_page_blocking(&renderer, &pdf_bytes, page_num).await {
            Ok(Ok(Some(png_bytes))) => {
                let ocr_res =
                    ocr_image_bytes_cancellable(&png_bytes, "png", ocr_model, provider, cancel)
                        .await;
                drop(png_bytes);
                match ocr_res {
                    Ok(t) if !t.is_empty() => {
                        output_pages.push(format!("--- Page {page_num} ---\n{t}"));
                        included_pages += 1;
                        ocr_done += 1;
                    }
                    Ok(_) => {
                        output_pages.push(format!(
                            "--- Page {page_num} ---\n[No text detected on this page.]"
                        ));
                        included_pages += 1;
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
                            "OCR: page failed"
                        );
                        output_pages
                            .push(format!("--- Page {page_num} ---\n[Page OCR failed: {e}]"));
                    }
                }
            }
            Ok(Ok(None)) => {
                tracing::warn!(
                    file_ext = %file_ext,
                    page = page_num,
                    rendered_total_pages,
                    "OCR: trailing PDF page was not rendered by pdfium"
                );
                output_pages.push(format!(
                    "--- Page {page_num} ---\n[Page could not be rendered for OCR.]"
                ));
            }
            Ok(Err(msg)) => {
                tracing::warn!(
                    file_ext = %file_ext,
                    page = page_num,
                    reason_kind = pdfium_reason_kind(&msg),
                    "OCR: trailing pdfium page render failed"
                );
                output_pages.push(format!(
                    "--- Page {page_num} ---\n[Page could not be rendered for OCR.]"
                ));
            }
            Err(e) => {
                tracing::warn!(
                    file_ext = %file_ext,
                    page = page_num,
                    is_panic = e.is_panic(),
                    "OCR: trailing pdfium page render task failed"
                );
                output_pages.push(format!(
                    "--- Page {page_num} ---\n[Page could not be rendered for OCR.]"
                ));
            }
        }
    }

    if included_pages == 0 {
        return Ok(OcrPageResult::err(
            filename,
            path_str,
            "Could not extract text from any page of this PDF.",
        ));
    }

    let inspected_total = total_pages.saturating_add(eligible_extra);
    let effective_total_sparse = total_sparse.saturating_add(eligible_extra);
    let effective_truncated_sparse = truncated_sparse.saturating_add(cap_skipped_extra);
    let all_inspected_scanned = effective_total_sparse == inspected_total;
    let doc_total_pages = native.real_total_pages.max(rendered_total_pages);
    let native_truncated_pages = native.truncated_pages || extra_truncated_by_native_cap > 0;
    let emit_ocr_truncation =
        effective_truncated_sparse > 0 || (all_inspected_scanned && native_truncated_pages);

    if emit_ocr_truncation {
        output_pages.push(format_ocr_truncation_notice(
            ocr_done,
            ocr_attempted,
            if all_inspected_scanned {
                doc_total_pages
            } else {
                effective_total_sparse
            },
            !all_inspected_scanned,
        ));
    }

    // For all-scanned PDFs (zero digital pages), the OCR notice above already
    // reports the true `doc_total_pages`; suppress the redundant native
    // page-cap line ("only the first 500 of 600 pages were extracted").
    if let Some(notice) = format_native_truncation_notice(
        native.truncated_bytes,
        native_truncated_pages && !all_inspected_scanned,
        inspected_total,
        doc_total_pages,
    ) {
        output_pages.push(notice);
    }

    let text = output_pages.join("\n\n");
    tracing::info!(
        file_ext = %file_ext,
        total_pages = doc_total_pages,
        pages = included_pages,
        ocr_pages = ocr_done,
        chars = text.len(),
        "OCR: hybrid/scanned PDF complete"
    );
    Ok(OcrPageResult::ok(filename, path_str, text, included_pages))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::io::Cursor;
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures_core::Stream;
    use medical_core::error::{AppError, AppResult};
    use medical_core::types::ToolDef;
    use medical_core::types::ai::{
        CompletionRequest, CompletionResponse, ModelInfo, StreamChunk, ToolCompletionResponse,
        UsageInfo,
    };

    use crate::ocr::MAX_PDF_OCR_PAGES;

    const RICH_NATIVE_BODY: &str = "Clinical progress note: Patient is clinically stable with normal vital signs and no acute cardiopulmonary symptoms.";

    fn tiny_png_bytes() -> Vec<u8> {
        let img = image::RgbImage::from_pixel(2, 2, image::Rgb([255, 255, 255]));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
            .expect("encode tiny png");
        out
    }

    fn write_synthetic_pdf(path: &Path, page_texts: &[String], malformed_pages_1based: &[usize]) {
        use lopdf::content::{Content, Operation};
        use lopdf::{Dictionary, Document, Object, Stream, dictionary};

        let malformed: HashSet<usize> = malformed_pages_1based.iter().copied().collect();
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
        let empty_stream_id = doc.add_object(Stream::new(dictionary! {}, vec![]));

        let mut kids = Vec::with_capacity(page_texts.len());
        for (idx, text) in page_texts.iter().enumerate() {
            let page_num = idx + 1;
            let content_id = if text.is_empty() {
                empty_stream_id
            } else {
                let content = Content {
                    operations: vec![
                        Operation::new("BT", vec![]),
                        Operation::new("Tf", vec!["F1".into(), 12.into()]),
                        Operation::new("Td", vec![72.into(), 720.into()]),
                        Operation::new("Tj", vec![Object::string_literal(text.as_str())]),
                        Operation::new("ET", vec![]),
                    ],
                };
                doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()))
            };

            let page_dict = if malformed.contains(&page_num) {
                // Intentionally omit MediaBox (and keep parent MediaBox absent
                // whenever `malformed_pages_1based` is non-empty) so touching
                // this page in `pdf_extract::output_doc` would panic.
                dictionary! {
                    "Type" => "Page",
                    "Parent" => pages_id,
                    "Resources" => resources_id,
                    "Contents" => content_id,
                }
            } else if !malformed.is_empty() {
                dictionary! {
                    "Type" => "Page",
                    "Parent" => pages_id,
                    "MediaBox" => media_box.clone(),
                    "Resources" => resources_id,
                    "Contents" => content_id,
                }
            } else {
                dictionary! {
                    "Type" => "Page",
                    "Parent" => pages_id,
                    "Contents" => content_id,
                }
            };
            let page_id = doc.add_object(page_dict);
            kids.push(Object::Reference(page_id));
        }

        let mut pages = Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            ("Kids", Object::Array(kids)),
            ("Count", Object::Integer(page_texts.len() as i64)),
            ("Resources", Object::Reference(resources_id)),
        ]);
        if malformed.is_empty() {
            pages.set("MediaBox", media_box);
        }
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        doc.save(path).unwrap();
    }

    struct CountingVisionProvider {
        calls: AtomicUsize,
    }

    impl CountingVisionProvider {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
            })
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl AiProvider for CountingVisionProvider {
        fn name(&self) -> &str {
            "counting-mock-vision"
        }

        async fn available_models(&self) -> AppResult<Vec<ModelInfo>> {
            Ok(vec![])
        }

        async fn complete(&self, _req: CompletionRequest) -> AppResult<CompletionResponse> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(CompletionResponse {
                content: format!("OCR text #{n}"),
                model: "mock-vision".to_string(),
                usage: UsageInfo::default(),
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

    type RenderHook = Box<dyn Fn(usize) -> Result<Option<Vec<u8>>, String> + Send + Sync>;

    struct GuardedMockRenderer {
        count_result: Result<usize, String>,
        ensure_ready_calls: AtomicUsize,
        rendered_pages: Mutex<Vec<usize>>,
        render_hook: RenderHook,
    }

    impl GuardedMockRenderer {
        fn fixed(total_pages: usize) -> Arc<Self> {
            let png = tiny_png_bytes();
            Arc::new(Self {
                count_result: Ok(total_pages),
                ensure_ready_calls: AtomicUsize::new(0),
                rendered_pages: Mutex::new(Vec::new()),
                render_hook: Box::new(move |p| {
                    if p >= 1 && p <= total_pages {
                        Ok(Some(png.clone()))
                    } else {
                        Ok(None)
                    }
                }),
            })
        }

        fn with_guard(
            total_pages: usize,
            guard: impl Fn(usize) -> Result<Option<Vec<u8>>, String> + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                count_result: Ok(total_pages),
                ensure_ready_calls: AtomicUsize::new(0),
                rendered_pages: Mutex::new(Vec::new()),
                render_hook: Box::new(guard),
            })
        }

        fn unavailable() -> Arc<Self> {
            Arc::new(Self {
                count_result: Err(PDFIUM_UNAVAILABLE_MSG.to_string()),
                ensure_ready_calls: AtomicUsize::new(0),
                rendered_pages: Mutex::new(Vec::new()),
                render_hook: Box::new(|_| Err(PDFIUM_UNAVAILABLE_MSG.to_string())),
            })
        }

        fn rendered(&self) -> Vec<usize> {
            self.rendered_pages.lock().unwrap().clone()
        }

        fn ensure_ready_count(&self) -> usize {
            self.ensure_ready_calls.load(Ordering::SeqCst)
        }
    }

    impl PdfPageRenderer for GuardedMockRenderer {
        fn ensure_ready(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
            self.ensure_ready_calls.fetch_add(1, Ordering::SeqCst);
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
            (self.render_hook)(page_num)
        }
    }

    #[tokio::test]
    async fn scanned_pdf_stops_early_at_max_pdf_ocr_pages_50() {
        let dir = tempfile::tempdir().unwrap();

        // 1. 60-page all-scanned PDF must stop at MAX_PDF_OCR_PAGES (50).
        let path_60 = dir.path().join("scanned-60.pdf");
        let pages_60: Vec<String> = (1..=60).map(|i| format!("FAX {i}/60")).collect();
        write_synthetic_pdf(&path_60, &pages_60, &[]);

        let png = tiny_png_bytes();
        let renderer = GuardedMockRenderer::with_guard(60, move |page_num| {
            assert!(
                page_num <= MAX_PDF_OCR_PAGES,
                "renderer must never be called past MAX_PDF_OCR_PAGES (got page {page_num})"
            );
            Ok(Some(png.clone()))
        });
        let vision = CountingVisionProvider::new();
        let provider: Arc<dyn AiProvider> = vision.clone();

        let res = process_pdf_file(
            &path_60,
            "scanned-60.pdf".into(),
            path_60.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider,
            MAX_PDF_OCR_PAGES,
            renderer.clone(),
        )
        .await
        .expect("60-page scanned PDF should succeed with truncation");

        assert!(res.error.is_none());
        assert_eq!(res.page_count, MAX_PDF_OCR_PAGES);
        assert_eq!(vision.call_count(), MAX_PDF_OCR_PAGES);
        assert_eq!(
            renderer.rendered(),
            (1..=MAX_PDF_OCR_PAGES).collect::<Vec<_>>()
        );
        assert!(
            res.text
                .contains("[Truncated: only the first 50 of 60 pages were OCR'd.]"),
            "unexpected output tail: {}",
            &res.text[res.text.len().saturating_sub(200)..]
        );

        // 2. Exact boundary: 50-page scanned PDF emits NO truncation notice.
        let path_50 = dir.path().join("scanned-50.pdf");
        let pages_50 = vec![String::new(); MAX_PDF_OCR_PAGES];
        write_synthetic_pdf(&path_50, &pages_50, &[]);
        let renderer_50 = GuardedMockRenderer::fixed(MAX_PDF_OCR_PAGES);
        let vision_50 = CountingVisionProvider::new();
        let provider_50: Arc<dyn AiProvider> = vision_50.clone();

        let res_50 = process_pdf_file(
            &path_50,
            "scanned-50.pdf".into(),
            path_50.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider_50,
            MAX_PDF_OCR_PAGES,
            renderer_50.clone(),
        )
        .await
        .expect("50-page scanned PDF should succeed cleanly");
        assert_eq!(res_50.page_count, MAX_PDF_OCR_PAGES);
        assert_eq!(vision_50.call_count(), MAX_PDF_OCR_PAGES);
        assert!(!res_50.text.contains("[Truncated:"));
    }

    #[tokio::test]
    async fn empty_native_tree_scanned_pdf_stops_early_at_max_pdf_ocr_pages_50() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty-native-65.pdf");
        // 0 pages visible to pdf-extract -> triggers Case 1 pdfium-only path.
        write_synthetic_pdf(&path, &[], &[]);

        let png = tiny_png_bytes();
        let renderer = GuardedMockRenderer::with_guard(65, move |page_num| {
            assert!(
                page_num <= MAX_PDF_OCR_PAGES,
                "Case 1 must never render past MAX_PDF_OCR_PAGES (got page {page_num})"
            );
            Ok(Some(png.clone()))
        });
        let vision = CountingVisionProvider::new();
        let provider: Arc<dyn AiProvider> = vision.clone();

        let res = process_pdf_file(
            &path,
            "empty-native-65.pdf".into(),
            path.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider,
            MAX_PDF_OCR_PAGES,
            renderer.clone(),
        )
        .await
        .expect("Case 1 scanned PDF should succeed with truncation");

        assert!(res.error.is_none());
        assert_eq!(res.page_count, MAX_PDF_OCR_PAGES);
        assert_eq!(vision.call_count(), MAX_PDF_OCR_PAGES);
        assert_eq!(
            renderer.rendered(),
            (1..=MAX_PDF_OCR_PAGES).collect::<Vec<_>>()
        );
        assert!(
            res.text
                .contains("[Truncated: only the first 50 of 65 pages were OCR'd.]")
        );
    }

    #[tokio::test]
    async fn hybrid_pdf_stops_early_at_max_pdf_ocr_pages_50_preserving_trailing_digital_pages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hybrid-80.pdf");

        // 80 pages: 1..=10 digital, 11..=70 scanned (60 sparse), 71..=80 digital.
        let mut page_texts = Vec::with_capacity(80);
        for p in 1..=80 {
            if (11..=70).contains(&p) {
                page_texts.push(format!("FAX STAMP P{p}"));
            } else {
                page_texts.push(format!("Digital Page {p}: {RICH_NATIVE_BODY}"));
            }
        }
        write_synthetic_pdf(&path, &page_texts, &[]);

        let png = tiny_png_bytes();
        let renderer = GuardedMockRenderer::with_guard(80, move |page_num| {
            assert!(
                (11..=60).contains(&page_num),
                "only first 50 sparse pages (11..=60) may be rendered; got page {page_num}"
            );
            Ok(Some(png.clone()))
        });
        let vision = CountingVisionProvider::new();
        let provider: Arc<dyn AiProvider> = vision.clone();

        let res = process_pdf_file(
            &path,
            "hybrid-80.pdf".into(),
            path.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider,
            MAX_PDF_OCR_PAGES,
            renderer.clone(),
        )
        .await
        .expect("80-page hybrid PDF should succeed");

        assert!(res.error.is_none());
        assert_eq!(renderer.rendered(), (11..=60).collect::<Vec<_>>());
        assert_eq!(vision.call_count(), MAX_PDF_OCR_PAGES);
        assert_eq!(res.page_count, 70, "20 digital + 50 OCR'd pages");
        assert!(res.text.contains("--- Page 1 ---\nDigital Page 1:"));
        assert!(res.text.contains("--- Page 80 ---\nDigital Page 80:"));
        assert!(!res.text.contains("--- Page 61 ---"));
        assert!(
            res.text
                .contains("[Truncated: only the first 50 of 60 scanned pages were OCR'd.]")
        );
    }

    #[tokio::test]
    async fn hybrid_pdf_over_500_pages_does_not_overflow_into_ocr_and_reports_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hybrid-515.pdf");

        let total = MAX_NATIVE_PDF_PAGES + 15; // 515 pages
        let sparse_set: HashSet<usize> = [10, 50, 100, 250, 499].into_iter().collect();
        let mut page_texts = Vec::with_capacity(total);
        for p in 1..=total {
            if sparse_set.contains(&p) {
                page_texts.push(String::new());
            } else {
                page_texts.push(format!("Digital Page {p}: {RICH_NATIVE_BODY}"));
            }
        }
        write_synthetic_pdf(&path, &page_texts, &[]);

        let png = tiny_png_bytes();
        let renderer = GuardedMockRenderer::with_guard(total, move |page_num| {
            assert!(
                page_num <= MAX_NATIVE_PDF_PAGES,
                "pages past MAX_NATIVE_PDF_PAGES ({MAX_NATIVE_PDF_PAGES}) must NEVER be rasterized/OCR'd; got page {page_num}"
            );
            Ok(Some(png.clone()))
        });
        let vision = CountingVisionProvider::new();
        let provider: Arc<dyn AiProvider> = vision.clone();

        let res = process_pdf_file(
            &path,
            "hybrid-515.pdf".into(),
            path.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider,
            MAX_PDF_OCR_PAGES,
            renderer.clone(),
        )
        .await
        .expect("515-page hybrid PDF should stay within limits");

        assert!(res.error.is_none());
        assert_eq!(renderer.rendered(), vec![10, 50, 100, 250, 499]);
        assert_eq!(vision.call_count(), 5);
        assert_eq!(
            res.page_count, MAX_NATIVE_PDF_PAGES,
            "included pages must stay bounded by MAX_NATIVE_PDF_PAGES (500)"
        );
        assert!(res.text.contains("--- Page 1 ---\nDigital Page 1:"));
        assert!(res.text.contains("--- Page 500 ---\nDigital Page 500:"));
        assert!(!res.text.contains("--- Page 501 ---"));
        assert!(
            res.text
                .contains("[Truncated: only the first 500 of 515 pages were extracted.]"),
            "missing 500-page truncation notice"
        );
        assert!(
            !res.text.contains("were OCR'd"),
            "must NOT emit false OCR truncation notice when only 5 pages needed OCR"
        );
    }

    #[tokio::test]
    async fn hybrid_pdf_over_500_pages_with_over_50_scanned_enforces_both_caps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hybrid-510-60scan.pdf");

        let total = MAX_NATIVE_PDF_PAGES + 10; // 510 pages
        // Pages 1..=60 sparse (60 scanned), pages 61..=510 digital (440 inside 500 + 10 past cap).
        let mut page_texts = Vec::with_capacity(total);
        for p in 1..=total {
            if p <= 60 {
                page_texts.push(String::new());
            } else {
                page_texts.push(format!("Digital Page {p}: {RICH_NATIVE_BODY}"));
            }
        }
        write_synthetic_pdf(&path, &page_texts, &[]);

        let png = tiny_png_bytes();
        let renderer = GuardedMockRenderer::with_guard(total, move |page_num| {
            assert!(
                page_num <= MAX_PDF_OCR_PAGES,
                "must stop rendering at page 50; got page {page_num}"
            );
            Ok(Some(png.clone()))
        });
        let vision = CountingVisionProvider::new();
        let provider: Arc<dyn AiProvider> = vision.clone();

        let res = process_pdf_file(
            &path,
            "hybrid-510-60scan.pdf".into(),
            path.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider,
            MAX_PDF_OCR_PAGES,
            renderer.clone(),
        )
        .await
        .expect("510-page hybrid PDF with 60 scanned pages should enforce both caps");

        assert!(res.error.is_none());
        assert_eq!(
            renderer.rendered(),
            (1..=MAX_PDF_OCR_PAGES).collect::<Vec<_>>()
        );
        assert_eq!(vision.call_count(), MAX_PDF_OCR_PAGES);
        assert_eq!(res.page_count, 490, "440 digital + 50 OCR'd pages");
        assert!(res.text.contains("--- Page 500 ---\nDigital Page 500:"));
        assert!(!res.text.contains("--- Page 501 ---"));
        assert!(
            res.text
                .contains("[Truncated: only the first 50 of 60 scanned pages were OCR'd.]")
        );
        assert!(
            res.text
                .contains("[Truncated: only the first 500 of 510 pages were extracted.]")
        );
    }

    #[tokio::test]
    async fn hybrid_pdf_over_500_pages_with_malformed_page_501_never_touches_page_501() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hybrid-505-bad501.pdf");

        let total = MAX_NATIVE_PDF_PAGES + 5; // 505 pages
        let mut page_texts = Vec::with_capacity(total);
        for p in 1..=total {
            if p == 2 {
                page_texts.push(String::new());
            } else {
                page_texts.push(format!("Digital Page {p}: {RICH_NATIVE_BODY}"));
            }
        }
        // Page 501 has no MediaBox — `pdf_extract::output_doc` would panic if
        // `PerPageBoundedOutput` did not stop in `end_page()` at page 500.
        write_synthetic_pdf(&path, &page_texts, &[MAX_NATIVE_PDF_PAGES + 1]);

        let bytes = std::fs::read(&path).unwrap();
        let native = extract_native_pdf_pages_from_bytes(
            &bytes,
            "pdf",
            MAX_NATIVE_PDF_PAGES,
            MAX_NATIVE_PDF_TEXT_BYTES,
        )
        .expect("native extraction must stop cleanly at page 500 without touching page 501");
        assert_eq!(native.pages.len(), MAX_NATIVE_PDF_PAGES);
        assert_eq!(native.real_total_pages, total);
        assert!(native.truncated_pages);
        assert!(!native.truncated_bytes);

        let renderer = GuardedMockRenderer::fixed(total);
        let vision = CountingVisionProvider::new();
        let provider: Arc<dyn AiProvider> = vision.clone();
        let res = process_pdf_file(
            &path,
            "hybrid-505-bad501.pdf".into(),
            path.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider,
            MAX_PDF_OCR_PAGES,
            renderer.clone(),
        )
        .await
        .expect("full pipeline must not panic on malformed page 501");

        assert!(res.error.is_none());
        assert_eq!(renderer.rendered(), vec![2]);
        assert_eq!(vision.call_count(), 1);
        assert_eq!(res.page_count, MAX_NATIVE_PDF_PAGES);
        assert!(
            res.text
                .contains("[Truncated: only the first 500 of 505 pages were extracted.]")
        );
    }

    #[tokio::test]
    async fn hybrid_pdf_over_500_pages_when_pdfium_unavailable_reports_native_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hybrid-505-offline.pdf");

        let total = MAX_NATIVE_PDF_PAGES + 5; // 505 pages
        let mut page_texts = Vec::with_capacity(total);
        for p in 1..=total {
            if p == 3 {
                page_texts.push(String::new());
            } else {
                page_texts.push(format!("Digital Page {p}: {RICH_NATIVE_BODY}"));
            }
        }
        write_synthetic_pdf(&path, &page_texts, &[]);

        let vision = CountingVisionProvider::new();
        let provider: Arc<dyn AiProvider> = vision.clone();
        let res = process_pdf_file(
            &path,
            "hybrid-505-offline.pdf".into(),
            path.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider,
            MAX_PDF_OCR_PAGES,
            GuardedMockRenderer::unavailable(),
        )
        .await
        .expect("offline pdfium fallback should preserve native pages and report truncation");

        assert!(res.error.is_none());
        assert_eq!(res.page_count, MAX_NATIVE_PDF_PAGES - 1);
        assert_eq!(vision.call_count(), 0);
        assert!(res.text.contains(PDFIUM_UNAVAILABLE_MSG));
        assert!(
            res.text
                .contains("[Truncated: only the first 500 of 505 pages were extracted.]")
        );
    }

    #[tokio::test]
    async fn hybrid_pdf_truncated_by_native_bytes_does_not_ocr_trailing_pages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hybrid-byte-cap.pdf");

        let mut page_texts = Vec::with_capacity(20);
        page_texts.push(String::new()); // page 1 sparse
        for p in 2..=20 {
            page_texts.push(format!("Digital Page {p}: {RICH_NATIVE_BODY}"));
        }
        write_synthetic_pdf(&path, &page_texts, &[]);

        // Cap native bytes tightly (~400 bytes -> ~3 digital pages extracted before cutoff).
        let png = tiny_png_bytes();
        let renderer = GuardedMockRenderer::with_guard(20, move |page_num| {
            assert_eq!(
                page_num, 1,
                "pages past native byte truncation must NOT be sent to pdfium/OCR; got page {page_num}"
            );
            Ok(Some(png.clone()))
        });
        let vision = CountingVisionProvider::new();
        let provider: Arc<dyn AiProvider> = vision.clone();

        let res = process_pdf_file_with_limits(
            &path,
            "hybrid-byte-cap.pdf".into(),
            path.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider,
            MAX_PDF_OCR_PAGES,
            MAX_NATIVE_PDF_PAGES,
            400,
            renderer.clone(),
            None,
        )
        .await
        .expect("byte-capped hybrid PDF should succeed cleanly");

        assert!(res.error.is_none());
        assert_eq!(renderer.rendered(), vec![1]);
        assert_eq!(vision.call_count(), 1);
        assert!(
            res.text
                .contains("[Truncated: native PDF text exceeded the extraction limit.]")
        );
        assert!(!res.text.contains("were OCR'd"));
    }

    #[tokio::test]
    async fn trailing_pdfium_recovery_stops_at_ocr_and_native_caps_without_huge_alloc() {
        let dir = tempfile::tempdir().unwrap();

        // Case A: Native parser only discovered 5 pages (3 digital + 2 sparse, NOT native-truncated),
        // while pdfium reports 100_000 pages. Must NOT allocate 100k slots, must stop at 50 OCR
        // pages total (2 sparse + 48 trailing), and must report both OCR & 500-page caps.
        let path_a = dir.path().join("trailing-huge.pdf");
        let pages_a = vec![
            format!("Digital 1: {RICH_NATIVE_BODY}"),
            String::new(),
            format!("Digital 3: {RICH_NATIVE_BODY}"),
            String::new(),
            format!("Digital 5: {RICH_NATIVE_BODY}"),
        ];
        write_synthetic_pdf(&path_a, &pages_a, &[]);

        let png = tiny_png_bytes();
        let renderer_a = GuardedMockRenderer::with_guard(100_000, move |page_num| {
            assert!(
                page_num <= 53,
                "must stop after 2 sparse + 48 trailing (page 53); got page {page_num}"
            );
            Ok(Some(png.clone()))
        });
        let vision_a = CountingVisionProvider::new();
        let provider_a: Arc<dyn AiProvider> = vision_a.clone();

        let res_a = process_pdf_file(
            &path_a,
            "trailing-huge.pdf".into(),
            path_a.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider_a,
            MAX_PDF_OCR_PAGES,
            renderer_a.clone(),
        )
        .await
        .expect("huge pdfium page count must stay bounded");

        assert!(res_a.error.is_none());
        assert_eq!(vision_a.call_count(), MAX_PDF_OCR_PAGES);
        assert_eq!(renderer_a.rendered().len(), MAX_PDF_OCR_PAGES);
        assert_eq!(res_a.page_count, 53, "3 digital + 50 OCR'd pages");
        assert!(
            res_a
                .text
                .contains("[Truncated: only the first 50 of 497 scanned pages were OCR'd.]")
        );
        assert!(
            res_a
                .text
                .contains("[Truncated: only the first 500 of 100000 pages were extracted.]")
        );

        // Case B: Native parser discovered 490 pages (488 digital + 2 sparse, NOT truncated),
        // while pdfium reports 550 pages. Trailing OCR must stop at page 500 (10 trailing pages),
        // never overflowing MAX_NATIVE_PDF_PAGES (500).
        let path_b = dir.path().join("trailing-cap-500.pdf");
        let mut pages_b = Vec::with_capacity(490);
        for p in 1..=490 {
            if p == 2 || p == 3 {
                pages_b.push(String::new());
            } else {
                pages_b.push(format!("Digital {p}: {RICH_NATIVE_BODY}"));
            }
        }
        write_synthetic_pdf(&path_b, &pages_b, &[]);

        let png_b = tiny_png_bytes();
        let renderer_b = GuardedMockRenderer::with_guard(550, move |page_num| {
            assert!(
                page_num <= MAX_NATIVE_PDF_PAGES,
                "trailing recovery must not exceed MAX_NATIVE_PDF_PAGES (got page {page_num})"
            );
            Ok(Some(png_b.clone()))
        });
        let vision_b = CountingVisionProvider::new();
        let provider_b: Arc<dyn AiProvider> = vision_b.clone();

        let res_b = process_pdf_file(
            &path_b,
            "trailing-cap-500.pdf".into(),
            path_b.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider_b,
            MAX_PDF_OCR_PAGES,
            renderer_b.clone(),
        )
        .await
        .expect("trailing recovery near 500 pages must stay bounded");

        assert!(res_b.error.is_none());
        assert_eq!(res_b.page_count, MAX_NATIVE_PDF_PAGES);
        assert_eq!(
            vision_b.call_count(),
            12,
            "2 sparse + 10 trailing (491..=500)"
        );
        let mut expected_rendered = vec![2, 3];
        expected_rendered.extend(491..=500);
        assert_eq!(renderer_b.rendered(), expected_rendered);
        assert!(
            res_b
                .text
                .contains("[Truncated: only the first 500 of 550 pages were extracted.]")
        );
    }

    #[tokio::test]
    async fn max_ocr_pages_zero_skips_pdfium_init_and_preserves_native_pages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hybrid-zero-cap.pdf");
        write_synthetic_pdf(
            &path,
            &[
                format!("Digital 1: {RICH_NATIVE_BODY}"),
                String::new(),
                format!("Digital 3: {RICH_NATIVE_BODY}"),
            ],
            &[],
        );

        let renderer = GuardedMockRenderer::with_guard(3, |_| {
            panic!("render_page must never be called when max_ocr_pages == 0")
        });
        let vision = CountingVisionProvider::new();
        let provider: Arc<dyn AiProvider> = vision.clone();

        let res = process_pdf_file(
            &path,
            "hybrid-zero-cap.pdf".into(),
            path.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider,
            0,
            renderer.clone(),
        )
        .await
        .expect("zero OCR cap should preserve native pages");

        assert!(res.error.is_none());
        assert_eq!(renderer.ensure_ready_count(), 0);
        assert!(renderer.rendered().is_empty());
        assert_eq!(vision.call_count(), 0);
        assert_eq!(res.page_count, 2);
        assert!(res.text.contains("Digital 1:"));
        assert!(res.text.contains("Digital 3:"));
        assert!(
            res.text
                .contains("[Truncated: only the first 0 of 1 scanned pages were OCR'd.]")
        );
    }

    #[tokio::test]
    async fn small_native_scanned_and_hybrid_pdf_regressions() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Small native digital PDF: skips pdfium + vision completely.
        let digital_path = dir.path().join("small-digital.pdf");
        write_synthetic_pdf(
            &digital_path,
            &[
                format!("Page 1 digital: {RICH_NATIVE_BODY}"),
                format!("Page 2 digital: {RICH_NATIVE_BODY}"),
                format!("Page 3 digital: {RICH_NATIVE_BODY}"),
            ],
            &[],
        );
        let digital_renderer =
            GuardedMockRenderer::with_guard(3, |_| panic!("digital PDF must never invoke pdfium"));
        let digital_vision = CountingVisionProvider::new();
        let res_digital = process_pdf_file(
            &digital_path,
            "small-digital.pdf".into(),
            digital_path.to_string_lossy().into_owned(),
            "glm-ocr",
            &(digital_vision.clone() as Arc<dyn AiProvider>),
            MAX_PDF_OCR_PAGES,
            digital_renderer.clone(),
        )
        .await
        .unwrap();
        assert!(res_digital.error.is_none());
        assert_eq!(res_digital.page_count, 3);
        assert_eq!(digital_renderer.ensure_ready_count(), 0);
        assert_eq!(digital_vision.call_count(), 0);
        assert!(!res_digital.text.contains("[Truncated:"));

        // 2. Small scanned PDF (3 pages): OCRs all 3 in order with no truncation.
        let scanned_path = dir.path().join("small-scanned.pdf");
        write_synthetic_pdf(
            &scanned_path,
            &[String::new(), "FAX P2".into(), String::new()],
            &[],
        );
        let scanned_renderer = GuardedMockRenderer::fixed(3);
        let scanned_vision = CountingVisionProvider::new();
        let res_scanned = process_pdf_file(
            &scanned_path,
            "small-scanned.pdf".into(),
            scanned_path.to_string_lossy().into_owned(),
            "glm-ocr",
            &(scanned_vision.clone() as Arc<dyn AiProvider>),
            MAX_PDF_OCR_PAGES,
            scanned_renderer.clone(),
        )
        .await
        .unwrap();
        assert!(res_scanned.error.is_none());
        assert_eq!(res_scanned.page_count, 3);
        assert_eq!(scanned_renderer.rendered(), vec![1, 2, 3]);
        assert_eq!(scanned_vision.call_count(), 3);
        assert!(!res_scanned.text.contains("[Truncated:"));

        // 3. Small hybrid PDF (4 pages: digital, scanned, digital, scanned).
        let hybrid_path = dir.path().join("small-hybrid.pdf");
        write_synthetic_pdf(
            &hybrid_path,
            &[
                format!("Hybrid P1: {RICH_NATIVE_BODY}"),
                String::new(),
                format!("Hybrid P3: {RICH_NATIVE_BODY}"),
                "FAX P4".into(),
            ],
            &[],
        );
        let hybrid_renderer = GuardedMockRenderer::fixed(4);
        let hybrid_vision = CountingVisionProvider::new();
        let res_hybrid = process_pdf_file(
            &hybrid_path,
            "small-hybrid.pdf".into(),
            hybrid_path.to_string_lossy().into_owned(),
            "glm-ocr",
            &(hybrid_vision.clone() as Arc<dyn AiProvider>),
            MAX_PDF_OCR_PAGES,
            hybrid_renderer.clone(),
        )
        .await
        .unwrap();
        assert!(res_hybrid.error.is_none());
        assert_eq!(res_hybrid.page_count, 4);
        assert_eq!(hybrid_renderer.rendered(), vec![2, 4]);
        assert_eq!(hybrid_vision.call_count(), 2);
        assert!(!res_hybrid.text.contains("[Truncated:"));
        let i1 = res_hybrid.text.find("--- Page 1 ---\nHybrid P1:").unwrap();
        let i2 = res_hybrid.text.find("--- Page 2 ---\nOCR text #1").unwrap();
        let i3 = res_hybrid.text.find("--- Page 3 ---\nHybrid P3:").unwrap();
        let i4 = res_hybrid.text.find("--- Page 4 ---\nOCR text #2").unwrap();
        assert!(i1 < i2 && i2 < i3 && i3 < i4);
    }

    #[tokio::test]
    async fn byte_truncated_trailing_digital_page_is_not_misclassified_as_sparse() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Hybrid PDF (page 1 sparse, pages 2..=20 digital) with `max_native_bytes = 420`:
        // cuts off digital page 5 mid-page with 1..49 non-whitespace chars.
        let hybrid_path = dir.path().join("hybrid-partial-page5.pdf");
        let mut page_texts = Vec::with_capacity(20);
        page_texts.push(String::new());
        for p in 2..=20 {
            page_texts.push(format!("Digital Page {p}: {RICH_NATIVE_BODY}"));
        }
        write_synthetic_pdf(&hybrid_path, &page_texts, &[]);

        let raw = std::fs::read(&hybrid_path).unwrap();
        let native =
            extract_native_pdf_pages_from_bytes(&raw, "pdf", MAX_NATIVE_PDF_PAGES, 420).unwrap();
        assert!(native.truncated_bytes);
        assert!(native.partial_last_page);
        assert_eq!(native.pages.len(), 5);
        let partial_chars = non_whitespace_char_count(native.pages.last().unwrap());
        assert!(
            (1..MIN_NATIVE_PDF_PAGE_CHARS).contains(&partial_chars),
            "expected partial trailing fragment with 1..49 non-whitespace chars, got {partial_chars}"
        );

        let png = tiny_png_bytes();
        let renderer = GuardedMockRenderer::with_guard(20, move |page_num| {
            assert_eq!(
                page_num, 1,
                "byte-truncated digital page 5 must NOT be rendered/OCR'd; got page {page_num}"
            );
            Ok(Some(png.clone()))
        });
        let vision = CountingVisionProvider::new();
        let provider: Arc<dyn AiProvider> = vision.clone();

        let res = process_pdf_file_with_limits(
            &hybrid_path,
            "hybrid-partial-page5.pdf".into(),
            hybrid_path.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider,
            MAX_PDF_OCR_PAGES,
            MAX_NATIVE_PDF_PAGES,
            420,
            renderer.clone(),
            None,
        )
        .await
        .expect("byte-truncated hybrid PDF should succeed");

        assert!(res.error.is_none());
        assert_eq!(renderer.rendered(), vec![1]);
        assert_eq!(vision.call_count(), 1);
        assert_eq!(res.page_count, 5);
        assert!(res.text.contains("--- Page 5 ---\nDigital Page 5"));
        assert!(
            res.text
                .contains("[Truncated: native PDF text exceeded the extraction limit.]")
        );

        // 2. All-digital PDF cut off mid-page on page 4 must stay on Case 2 fast path
        // (never initializes pdfium, never calls OCR, never appends PDFIUM_UNAVAILABLE_MSG).
        let digital_path = dir.path().join("digital-partial-page4.pdf");
        let digital_pages: Vec<String> = (1..=10)
            .map(|p| format!("Digital Page {p}: {RICH_NATIVE_BODY}"))
            .collect();
        write_synthetic_pdf(&digital_path, &digital_pages, &[]);

        let raw_dig = std::fs::read(&digital_path).unwrap();
        let native_dig =
            extract_native_pdf_pages_from_bytes(&raw_dig, "pdf", MAX_NATIVE_PDF_PAGES, 420)
                .unwrap();
        assert!(native_dig.truncated_bytes);
        assert!(native_dig.partial_last_page);
        let dig_partial_chars = non_whitespace_char_count(native_dig.pages.last().unwrap());
        assert!(
            (1..MIN_NATIVE_PDF_PAGE_CHARS).contains(&dig_partial_chars),
            "expected partial trailing fragment with 1..49 non-whitespace chars, got {dig_partial_chars}"
        );

        let unavailable_renderer = GuardedMockRenderer::unavailable();
        let dig_vision = CountingVisionProvider::new();
        let dig_res = process_pdf_file_with_limits(
            &digital_path,
            "digital-partial-page4.pdf".into(),
            digital_path.to_string_lossy().into_owned(),
            "glm-ocr",
            &(dig_vision.clone() as Arc<dyn AiProvider>),
            MAX_PDF_OCR_PAGES,
            MAX_NATIVE_PDF_PAGES,
            420,
            unavailable_renderer.clone(),
            None,
        )
        .await
        .expect("all-digital byte-truncated PDF must stay on digital fast path");

        assert!(dig_res.error.is_none());
        assert_eq!(unavailable_renderer.ensure_ready_count(), 0);
        assert_eq!(dig_vision.call_count(), 0);
        assert!(!dig_res.text.contains(PDFIUM_UNAVAILABLE_MSG));
        assert!(
            dig_res
                .text
                .contains("[Truncated: native PDF text exceeded the extraction limit.]")
        );

        // 3. Isolated per-page fallback path (malformed page 1 forces per-page extraction):
        // byte cutoff mid-page 5 must still mark `partial_last_page` and not OCR page 5.
        let malformed_path = dir.path().join("hybrid-malformed-partial-page5.pdf");
        write_synthetic_pdf(&malformed_path, &page_texts, &[1]);

        let raw_mal = std::fs::read(&malformed_path).unwrap();
        let native_mal =
            extract_native_pdf_pages_from_bytes(&raw_mal, "pdf", MAX_NATIVE_PDF_PAGES, 420)
                .unwrap();
        assert!(native_mal.truncated_bytes);
        assert!(native_mal.partial_last_page);
        assert_eq!(native_mal.pages.len(), 5);

        let png_mal = tiny_png_bytes();
        let mal_renderer = GuardedMockRenderer::with_guard(20, move |page_num| {
            assert_eq!(
                page_num, 1,
                "isolated per-page byte cutoff on page 5 must not render page {page_num}"
            );
            Ok(Some(png_mal.clone()))
        });
        let mal_vision = CountingVisionProvider::new();
        let mal_res = process_pdf_file_with_limits(
            &malformed_path,
            "hybrid-malformed-partial-page5.pdf".into(),
            malformed_path.to_string_lossy().into_owned(),
            "glm-ocr",
            &(mal_vision.clone() as Arc<dyn AiProvider>),
            MAX_PDF_OCR_PAGES,
            MAX_NATIVE_PDF_PAGES,
            420,
            mal_renderer.clone(),
            None,
        )
        .await
        .expect("isolated per-page byte-truncated PDF should succeed");

        assert!(mal_res.error.is_none());
        assert_eq!(mal_renderer.rendered(), vec![1]);
        assert_eq!(mal_vision.call_count(), 1);
    }

    #[tokio::test]
    async fn all_scanned_pdf_over_500_pages_emits_single_accurate_ocr_truncation_notice() {
        let dir = tempfile::tempdir().unwrap();

        // Case A: 600-page all-scanned PDF where pdf-extract sees all 600 sparse pages
        // (native caps at 500 -> truncated_pages = true, real_total_pages = 600).
        let path_600 = dir.path().join("scanned-600.pdf");
        let pages_600: Vec<String> = (1..=600).map(|i| format!("FAX {i}/600")).collect();
        write_synthetic_pdf(&path_600, &pages_600, &[]);

        let png = tiny_png_bytes();
        let renderer_600 = GuardedMockRenderer::with_guard(600, move |page_num| {
            assert!(
                page_num <= MAX_PDF_OCR_PAGES,
                "must stop rendering at page 50; got page {page_num}"
            );
            Ok(Some(png.clone()))
        });
        let vision_600 = CountingVisionProvider::new();
        let provider_600: Arc<dyn AiProvider> = vision_600.clone();

        let res_600 = process_pdf_file(
            &path_600,
            "scanned-600.pdf".into(),
            path_600.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider_600,
            MAX_PDF_OCR_PAGES,
            renderer_600.clone(),
        )
        .await
        .expect("600-page all-scanned PDF should succeed with a single accurate notice");

        assert!(res_600.error.is_none());
        assert_eq!(res_600.page_count, MAX_PDF_OCR_PAGES);
        assert_eq!(vision_600.call_count(), MAX_PDF_OCR_PAGES);
        assert_eq!(
            renderer_600.rendered(),
            (1..=MAX_PDF_OCR_PAGES).collect::<Vec<_>>()
        );
        assert!(
            res_600
                .text
                .contains("[Truncated: only the first 50 of 600 pages were OCR'd.]"),
            "expected single accurate 50-of-600 notice, got tail: {}",
            &res_600.text[res_600.text.len().saturating_sub(250)..]
        );
        assert!(
            !res_600.text.contains("of 500 pages were OCR'd"),
            "must not under-count total as 500"
        );
        assert!(
            !res_600.text.contains("were extracted"),
            "must not emit contradictory native 500-of-600 extraction notice"
        );

        // Case B: Native sees 50 sparse pages (untruncated natively) while pdfium
        // reports 600 pages (`extra_truncated_by_native_cap = 100`).
        let path_50_of_600 = dir.path().join("scanned-50-native-600-pdfium.pdf");
        let pages_50: Vec<String> = (1..=50).map(|i| format!("FAX {i}")).collect();
        write_synthetic_pdf(&path_50_of_600, &pages_50, &[]);

        let png_b = tiny_png_bytes();
        let renderer_b = GuardedMockRenderer::with_guard(600, move |page_num| {
            assert!(
                page_num <= MAX_PDF_OCR_PAGES,
                "must stop rendering at page 50; got page {page_num}"
            );
            Ok(Some(png_b.clone()))
        });
        let vision_b = CountingVisionProvider::new();
        let provider_b: Arc<dyn AiProvider> = vision_b.clone();

        let res_b = process_pdf_file(
            &path_50_of_600,
            "scanned-50-native-600-pdfium.pdf".into(),
            path_50_of_600.to_string_lossy().into_owned(),
            "glm-ocr",
            &provider_b,
            MAX_PDF_OCR_PAGES,
            renderer_b.clone(),
        )
        .await
        .expect("trailing-truncated 600-page all-scanned PDF should emit single accurate notice");

        assert!(res_b.error.is_none());
        assert_eq!(res_b.page_count, MAX_PDF_OCR_PAGES);
        assert_eq!(vision_b.call_count(), MAX_PDF_OCR_PAGES);
        assert_eq!(
            renderer_b.rendered(),
            (1..=MAX_PDF_OCR_PAGES).collect::<Vec<_>>()
        );
        assert!(
            res_b
                .text
                .contains("[Truncated: only the first 50 of 600 pages were OCR'd.]"),
            "expected single accurate 50-of-600 notice, got tail: {}",
            &res_b.text[res_b.text.len().saturating_sub(250)..]
        );
        assert!(
            !res_b.text.contains("of 500 pages were OCR'd"),
            "must not under-count total as 500"
        );
        assert!(
            !res_b.text.contains("were extracted"),
            "must not emit contradictory native extraction notice"
        );
    }

    #[tokio::test]
    async fn empty_native_pages_due_to_truncation_never_falls_into_case_1_ocr() {
        let dir = tempfile::tempdir().unwrap();

        // Case A: Page-1 whitespace bomb exceeding `max_native_bytes` before any
        // non-whitespace character -> `native.pages` is empty with `truncated_bytes = true`.
        let ws_path = dir.path().join("page1-whitespace-bomb.pdf");
        let whitespace_bomb = " ".repeat(2048);
        write_synthetic_pdf(
            &ws_path,
            &[
                whitespace_bomb,
                format!("Page 2: {RICH_NATIVE_BODY}"),
                format!("Page 3: {RICH_NATIVE_BODY}"),
            ],
            &[],
        );

        let raw_ws = std::fs::read(&ws_path).unwrap();
        let native_ws =
            extract_native_pdf_pages_from_bytes(&raw_ws, "pdf", MAX_NATIVE_PDF_PAGES, 128).unwrap();
        assert!(native_ws.pages.is_empty());
        assert!(native_ws.truncated_bytes);
        assert!(!native_ws.partial_last_page);

        let ws_renderer = GuardedMockRenderer::with_guard(3, |_| {
            panic!("pdfium must NEVER be invoked when native extraction hit max_native_bytes")
        });
        let ws_vision = CountingVisionProvider::new();
        let ws_res = process_pdf_file_with_limits(
            &ws_path,
            "page1-whitespace-bomb.pdf".into(),
            ws_path.to_string_lossy().into_owned(),
            "glm-ocr",
            &(ws_vision.clone() as Arc<dyn AiProvider>),
            MAX_PDF_OCR_PAGES,
            MAX_NATIVE_PDF_PAGES,
            128,
            ws_renderer.clone(),
            None,
        )
        .await
        .expect("page-1 whitespace bomb should return byte truncation notice cleanly");

        assert!(ws_res.error.is_none());
        assert_eq!(ws_res.page_count, 0);
        assert_eq!(ws_renderer.ensure_ready_count(), 0);
        assert!(ws_renderer.rendered().is_empty());
        assert_eq!(ws_vision.call_count(), 0);
        assert_eq!(
            ws_res.text,
            "[Truncated: native PDF text exceeded the extraction limit.]"
        );

        // Case B: `max_native_pages == 0` on a 3-page PDF -> `native.pages` is empty
        // with `truncated_pages = true`, must NOT fall into Case 1 OCR.
        let zero_pages_path = dir.path().join("max-native-pages-zero.pdf");
        write_synthetic_pdf(
            &zero_pages_path,
            &[
                format!("Page 1: {RICH_NATIVE_BODY}"),
                format!("Page 2: {RICH_NATIVE_BODY}"),
                format!("Page 3: {RICH_NATIVE_BODY}"),
            ],
            &[],
        );

        let zp_renderer = GuardedMockRenderer::with_guard(3, |_| {
            panic!("pdfium must NEVER be invoked when max_native_pages == 0")
        });
        let zp_vision = CountingVisionProvider::new();
        let zp_res = process_pdf_file_with_limits(
            &zero_pages_path,
            "max-native-pages-zero.pdf".into(),
            zero_pages_path.to_string_lossy().into_owned(),
            "glm-ocr",
            &(zp_vision.clone() as Arc<dyn AiProvider>),
            MAX_PDF_OCR_PAGES,
            0,
            MAX_NATIVE_PDF_TEXT_BYTES,
            zp_renderer.clone(),
            None,
        )
        .await
        .expect("max_native_pages == 0 should return page truncation notice cleanly");

        assert!(zp_res.error.is_none());
        assert_eq!(zp_res.page_count, 0);
        assert_eq!(zp_renderer.ensure_ready_count(), 0);
        assert!(zp_renderer.rendered().is_empty());
        assert_eq!(zp_vision.call_count(), 0);
        assert_eq!(
            zp_res.text,
            "[Truncated: only the first 0 of 3 pages were extracted.]"
        );
    }
}
