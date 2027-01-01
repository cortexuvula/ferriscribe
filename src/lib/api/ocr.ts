import { invoke } from '@tauri-apps/api/core';
import { invokeWithOfflineHandling } from './invokeWithOfflineHandling';
import { sanitizedErr } from '../utils/sanitizedErr';

export interface OcrPageResult {
  filename: string;
  path?: string;
  text: string;
  page_count: number;
  error?: string | null;
}

export interface OcrDocumentsOptions {
  /** Optional abort signal to cancel pending offline-dialog retries on clear/switch. */
  signal?: AbortSignal;
  /** Optional per-request batch ID so cancellation only affects this batch. */
  batchId?: string;
}

/** OCR document files and return extracted text. */
export async function ocrDocuments(
  filePaths: string[],
  options?: OcrDocumentsOptions,
): Promise<OcrPageResult[]> {
  const trimmedBatchId = options?.batchId?.trim();
  const args: Record<string, unknown> = trimmedBatchId
    ? { filePaths, batchId: trimmedBatchId }
    : { filePaths };
  return invokeWithOfflineHandling<OcrPageResult[]>(
    'ocr_documents',
    args,
    options?.signal ? { recordingSaved: false, signal: options.signal } : { recordingSaved: false },
  );
}

/**
 * Cancel active backend OCR document batches (best-effort).
 *
 * When `batchId` is provided, only backend batches matching that ID are
 * cancelled so clearing or unmounting one tab cannot abort another tab's OCR.
 * When `batchId` is omitted, all active backend batches are cancelled.
 */
export async function cancelOcrDocuments(batchId?: string): Promise<void> {
  try {
    if (batchId !== undefined) {
      const trimmed = batchId.trim();
      if (!trimmed) return;
      await invoke('ocr_cancel', { batchId: trimmed });
    } else {
      await invoke('ocr_cancel');
    }
  } catch (e) {
    console.warn('ocr_cancel failed:', sanitizedErr(e));
  }
}
