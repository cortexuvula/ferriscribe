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
struct PerPageBoundedOutput {
    inner: pdf_extract::PlainTextOutput<SharedTextWriter>,
    state: Rc<RefCell<BoundedTextState>>,
    pages: Vec<String>,
    max_pages: usize,
    truncated_pages: bool,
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
            truncated_pages: false,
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
            self.truncated_pages = true;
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
        });
    }

    let capped_pages = real_total_pages.min(max_native_pages);
    let mut truncated_pages = real_total_pages > capped_pages;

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
    let mut next_start_idx = 0usize;

    // Fast O(N) path: single `output_doc` walk when every capped page passed
    // pre-validation (avoids O(N²) `doc.get_pages()` calls inside `output_doc_page`).
    if all_valid {
        let mut dev = PerPageBoundedOutput::new(capped_pages, max_native_bytes);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pdf_extract::output_doc(&doc, &mut dev)
        }));
        let hit_bytes = dev.state.borrow().truncated_bytes;
        let hit_pages = dev.truncated_pages;
        pages = dev.pages;

        if hit_bytes {
            truncated_bytes = true;
            let partial = std::mem::take(&mut dev.state.borrow_mut().current);
            let trimmed = partial.trim().to_string();
            if !trimmed.is_empty() && pages.len() < capped_pages {
                pages.push(trimmed);
            }
            next_start_idx = capped_pages;
        } else if hit_pages {
            truncated_pages = true;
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
                MAX_NATIVE_PDF_PAGES,
                MAX_NATIVE_PDF_TEXT_BYTES,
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
    if native_pages.is_empty() {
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

    let total_pages = native_pages.len();
    let sparse_pages: Vec<usize> = native_pages
        .iter()
        .enumerate()
        .filter_map(|(idx, text)| page_needs_ocr(text).then_some(idx + 1))
        .collect();

    // Case 2: Every page has rich native digital text — fast path, never
    // initializes/loads pdfium or calls the vision model.
    if sparse_pages.is_empty() {
        let mut text = native_pages.join("\n\n");
        if native.truncated_bytes {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str("[Truncated: native PDF text exceeded the extraction limit.]");
        } else if native.truncated_pages {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&format!(
                "[Truncated: only the first {} of {} pages were extracted.]",
                total_pages, native.real_total_pages
            ));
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
    // or failed native text pre-validation/extraction). Lazily initialize pdfium.
    let total_sparse = sparse_pages.len();
    let pages_to_ocr: Vec<usize> = sparse_pages.iter().copied().take(max_ocr_pages).collect();
    let requested_set: HashSet<usize> = pages_to_ocr.iter().copied().collect();
    let truncated_sparse = total_sparse.saturating_sub(pages_to_ocr.len());

    tracing::info!(
        file_ext = %file_ext,
        total_pages,
        native_pages = total_pages - total_sparse,
        ocr_pages = pages_to_ocr.len(),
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
            if total_pages == 1 {
                return Ok(OcrPageResult::ok(
                    filename,
                    path_str,
                    format!("{}\n{msg}", native_pages[0]),
                    1,
                ));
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

    let effective_total_pages = total_pages.max(rendered_total_pages);
    let mut output_pages: Vec<String> = Vec::with_capacity(effective_total_pages + 1);
    let mut included_pages: usize = 0;
    let mut ocr_done: usize = 0;
    let mut ocr_attempted: usize = 0;

    for (idx, native_text) in native_pages.iter().enumerate() {
        let page_num = idx + 1;
        if !page_needs_ocr(native_text) {
            output_pages.push(format!("--- Page {page_num} ---\n{native_text}"));
            included_pages += 1;
        } else if requested_set.contains(&page_num) {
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
        // Sparse pages past `max_ocr_pages` are omitted here and surfaced via
        // the truncation notice below.
    }

    // #87.3 defense-in-depth: if pdfium reported more pages than the native
    // parser discovered, lazily OCR any trailing pages within remaining budget.
    // `cap_skipped_extra` tracks ONLY pages skipped due to `max_ocr_pages` so
    // render failures emit explicit inline notices instead of false truncation.
    let mut cap_skipped_extra = 0usize;
    if rendered_total_pages > total_pages {
        for page_num in (total_pages + 1)..=rendered_total_pages {
            if ocr_attempted >= max_ocr_pages {
                cap_skipped_extra += 1;
                continue;
            }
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
    }

    if included_pages == 0 {
        return Ok(OcrPageResult::err(
            filename,
            path_str,
            "Could not extract text from any page of this PDF.",
        ));
    }

    let effective_total_sparse = total_sparse + rendered_total_pages.saturating_sub(total_pages);
    let effective_truncated_sparse = truncated_sparse + cap_skipped_extra;

    if effective_truncated_sparse > 0 {
        let all_scanned = effective_total_sparse == effective_total_pages;
        output_pages.push(format_ocr_truncation_notice(
            ocr_done,
            ocr_attempted,
            if all_scanned {
                effective_total_pages
            } else {
                effective_total_sparse
            },
            !all_scanned,
        ));
    } else if native.truncated_bytes {
        output_pages
            .push("[Truncated: native PDF text exceeded the extraction limit.]".to_string());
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
    Ok(OcrPageResult::ok(filename, path_str, text, included_pages))
}
