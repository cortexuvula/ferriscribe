import { invokeWithOfflineHandling } from './invokeWithOfflineHandling';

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
