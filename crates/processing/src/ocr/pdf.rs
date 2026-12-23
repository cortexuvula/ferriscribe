//! Hybrid PDF text extraction + lazy pdfium rasterization for sparse/scanned pages.
//!
//! Digital pages with rich embedded text keep their fast native text without
//! invoking pdfium or the vision model. Sparse/scanned pages (empty scans,
//! 1-line fax headers, EHR watermarks, or pages whose native font/CMap stream
//! failed extraction) are rendered lazily one page at a time via
//! [`PdfPageRenderer`], OCR'd, and dropped before rendering the next page.
//!
//! **HIPAA note:** Logs carry only static file-type labels, static error
//! categories, page counts, and character counts — never file paths, patient
//! filenames, extracted content, or raw parser error strings.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use medical_core::traits::ai_provider::AiProvider;

use super::pdfium::{PDFIUM_UNAVAILABLE_MSG, PdfPageRenderer};
use super::{
    MAX_OCR_FILE_BYTES, OcrError, OcrPageResult, ocr_error_category, ocr_image_bytes,
    read_file_bounded_nofollow,
};

/// Minimum non-whitespace characters a PDF page's embedded text layer must
/// contain to be treated as complete native digital text. Pages below this
/// threshold (empty scans, 1-line fax headers, EHR watermarks, bare page
/// numbers) are rasterized and OCR'd via pdfium.
pub(super) const MIN_NATIVE_PDF_PAGE_CHARS: usize = 50;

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

/// Extract embedded text from a PDF using `pdf-extract` (test-only helper).
#[cfg(test)]
pub(super) fn extract_pdf_text(path: &Path) -> Result<String, OcrError> {
    let bytes = read_file_bounded_nofollow(path, MAX_OCR_FILE_BYTES)?;
    let text = pdf_extract::extract_text_from_mem(&bytes)
        .map_err(|e| OcrError::PdfExtraction(e.to_string()))?;
    Ok(text.trim().to_string())
}

/// Extract native text per page across the PDF's real page count (#87.3).
///
/// Opens the PDF via `open_readonly_nofollow` + bounded read into RAM so
/// symlinks and oversized files cannot bypass checks via TOCTOU. Each page
/// `1..=N` is extracted individually with per-page error and panic isolation so
/// a broken font/CMap on page `k` routes only page `k` to pdfium OCR instead
/// of silently dropping pages `k..=N`.
fn extract_native_pdf_pages(path: &Path, file_ext: &'static str) -> Result<Vec<String>, OcrError> {
    let bytes = read_file_bounded_nofollow(path, MAX_OCR_FILE_BYTES)?;
    let mut doc = pdf_extract::Document::load_mem(&bytes)
        .map_err(|e| OcrError::PdfExtraction(e.to_string()))?;
    if doc.is_encrypted() {
        doc.decrypt("")
            .map_err(|e| OcrError::PdfExtraction(e.to_string()))?;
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

/// Render a single page off the Tokio async runtime using `renderer`.
async fn render_page_blocking(
    renderer: &Arc<dyn PdfPageRenderer>,
    path: &Path,
    page_num: usize,
) -> Result<Result<Option<Vec<u8>>, String>, tokio::task::JoinError> {
    let renderer = Arc::clone(renderer);
    let path_buf = path.to_path_buf();
    tokio::task::spawn_blocking(move || renderer.render_page(&path_buf, page_num)).await
}

/// Process a single PDF file using per-page text extraction + lazy selective
/// pdfium rasterization for sparse/scanned pages.
///
/// - Completely text-rich digital PDFs return immediately without invoking
///   `renderer` or the vision provider.
/// - Sparse/scanned pages are rendered lazily one page at a time (dropping
///   each PNG immediately after OCR), capped at `max_ocr_pages`.
/// - `OcrError::EndpointOffline` short-circuits immediately and propagates to
///   the caller without burning remaining pages against an offline server.
/// - Failed pages do NOT increment `page_count` or `ocr_done`.
pub(super) async fn process_pdf_file(
    path: &Path,
    filename: String,
    path_str: String,
    ocr_model: &str,
    provider: &Arc<dyn AiProvider>,
    max_ocr_pages: usize,
    renderer: Arc<dyn PdfPageRenderer>,
) -> Result<OcrPageResult, OcrError> {
    let file_ext = "pdf";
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
        Ok(Err(_)) => {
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

    // Case 1: pdf-extract yielded 0 pages (e.g. empty/unextractable page tree) —
    // fall back to lazy page-by-page pdfium rasterization.
    if native_pages.is_empty() {
        tracing::info!(
            file_ext = %file_ext,
            "OCR: PDF yielded 0 native pages — trying pdfium rasterization"
        );
        let renderer_cnt = Arc::clone(&renderer);
        let path_cnt = path.to_path_buf();
        let count_res =
            tokio::task::spawn_blocking(move || renderer_cnt.page_count(&path_cnt)).await;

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
            match render_page_blocking(&renderer, path, page_num).await {
                Ok(Ok(Some(png_bytes))) => {
                    let ocr_res = ocr_image_bytes(&png_bytes, "png", ocr_model, provider).await;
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
            pages.push(format!(
                "[Truncated: only the first {ocr_done} of {total_pages} pages were OCR'd.]"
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
        return Ok(OcrPageResult::ok(filename, path_str, text, total_pages));
    }

    // Case 3: Some or all pages are sparse (scanned, fax-stamped, watermarked,
    // or failed native text extraction).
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

    let renderer_cnt = Arc::clone(&renderer);
    let path_cnt = path.to_path_buf();
    let count_res = tokio::task::spawn_blocking(move || renderer_cnt.page_count(&path_cnt)).await;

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
            ocr_attempted += 1;
            match render_page_blocking(&renderer, path, page_num).await {
                Ok(Ok(Some(png_bytes))) => {
                    let ocr_res = ocr_image_bytes(&png_bytes, "png", ocr_model, provider).await;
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
    // parser discovered, lazily OCR any trailing pages within remaining budget
    // and account for unrendered trailing pages in the truncation notice.
    let mut unrendered_extra = 0usize;
    if rendered_total_pages > total_pages {
        for page_num in (total_pages + 1)..=rendered_total_pages {
            if ocr_attempted >= max_ocr_pages {
                unrendered_extra += 1;
                continue;
            }
            ocr_attempted += 1;
            match render_page_blocking(&renderer, path, page_num).await {
                Ok(Ok(Some(png_bytes))) => {
                    let ocr_res = ocr_image_bytes(&png_bytes, "png", ocr_model, provider).await;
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
                Ok(Ok(None)) | Ok(Err(_)) | Err(_) => {
                    unrendered_extra += 1;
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
    Ok(OcrPageResult::ok(filename, path_str, text, included_pages))
}
