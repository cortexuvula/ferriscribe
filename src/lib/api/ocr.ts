import { invokeWithOfflineHandling } from './invokeWithOfflineHandling';

export interface OcrPageResult {
  filename: string;
  path?: string;
  text: string;
  page_count: number;
  error?: string | null;
}

/** OCR document files and return extracted text. */
export async function ocrDocuments(filePaths: string[]): Promise<OcrPageResult[]> {
  return invokeWithOfflineHandling<OcrPageResult[]>(
    'ocr_documents',
    { filePaths },
    { recordingSaved: false },
  );
}
