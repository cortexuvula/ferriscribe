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
}

/** OCR document files and return extracted text. */
export async function ocrDocuments(
  filePaths: string[],
  options?: OcrDocumentsOptions,
): Promise<OcrPageResult[]> {
  return invokeWithOfflineHandling<OcrPageResult[]>(
    'ocr_documents',
    { filePaths },
    options?.signal ? { recordingSaved: false, signal: options.signal } : { recordingSaved: false },
  );
}

/** Cancel any active backend OCR document batches (best-effort). */
export async function cancelOcrDocuments(): Promise<void> {
  try {
    await invoke('ocr_cancel');
  } catch (e) {
    console.warn('ocr_cancel failed:', sanitizedErr(e));
  }
}
