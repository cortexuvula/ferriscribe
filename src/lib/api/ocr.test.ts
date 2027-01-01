import { describe, it, expect, vi, beforeEach } from 'vitest';

// Mock the Tauri core invoke and offline-handling wrapper.
const mockInvoke = vi.fn();
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args),
}));

const mockInvokeWithOfflineHandling = vi.fn();
vi.mock('./invokeWithOfflineHandling', () => ({
  invokeWithOfflineHandling: (...args: unknown[]) => mockInvokeWithOfflineHandling(...args),
  OfflineCancelled: class OfflineCancelled extends Error {},
}));

import { ocrDocuments, cancelOcrDocuments } from './ocr';

beforeEach(() => {
  mockInvoke.mockReset();
  mockInvokeWithOfflineHandling.mockReset();
});

describe('ocr api', () => {
  it('passes filePaths and recordingSaved: false to ocr_documents command', async () => {
    mockInvokeWithOfflineHandling.mockResolvedValue([
      {
        filename: 'test.pdf',
        path: '/path/to/test.pdf',
        text: 'extracted text',
        page_count: 1,
        error: null,
      },
    ]);

    const results = await ocrDocuments(['/path/to/test.pdf']);

    expect(mockInvokeWithOfflineHandling).toHaveBeenCalledWith(
      'ocr_documents',
      { filePaths: ['/path/to/test.pdf'] },
      { recordingSaved: false },
    );
    expect(results).toHaveLength(1);
    expect(results[0].filename).toBe('test.pdf');
  });

  it('returns empty array for empty input', async () => {
    mockInvokeWithOfflineHandling.mockResolvedValue([]);
    const results = await ocrDocuments([]);
    expect(results).toEqual([]);
  });

  it('propagates errors from invokeWithOfflineHandling', async () => {
    mockInvokeWithOfflineHandling.mockRejectedValue(new Error('model not loaded'));
    await expect(ocrDocuments(['/path/to/img.png'])).rejects.toThrow('model not loaded');
  });

  it('forwards optional AbortSignal to invokeWithOfflineHandling', async () => {
    mockInvokeWithOfflineHandling.mockResolvedValue([]);
    const controller = new AbortController();

    await ocrDocuments(['/path/to/scan.pdf'], { signal: controller.signal });

    expect(mockInvokeWithOfflineHandling).toHaveBeenCalledWith(
      'ocr_documents',
      { filePaths: ['/path/to/scan.pdf'] },
      { recordingSaved: false, signal: controller.signal },
    );
  });

  it('forwards trimmed optional batchId to ocr_documents command', async () => {
    mockInvokeWithOfflineHandling.mockResolvedValue([]);

    await ocrDocuments(['/path/to/scan.pdf'], { batchId: '  batch-123  ' });

    expect(mockInvokeWithOfflineHandling).toHaveBeenCalledWith(
      'ocr_documents',
      { filePaths: ['/path/to/scan.pdf'], batchId: 'batch-123' },
      { recordingSaved: false },
    );
  });

  it('omits empty or whitespace-only batchId when calling ocr_documents', async () => {
    mockInvokeWithOfflineHandling.mockResolvedValue([]);

    await ocrDocuments(['/path/to/scan.pdf'], { batchId: '   ' });

    expect(mockInvokeWithOfflineHandling).toHaveBeenCalledWith(
      'ocr_documents',
      { filePaths: ['/path/to/scan.pdf'] },
      { recordingSaved: false },
    );
  });

  it('cancelOcrDocuments invokes ocr_cancel without args when batchId is omitted', async () => {
    mockInvoke.mockResolvedValue(1);

    await cancelOcrDocuments();

    expect(mockInvoke).toHaveBeenCalledWith('ocr_cancel');
  });

  it('cancelOcrDocuments scopes ocr_cancel when batchId is provided', async () => {
    mockInvoke.mockResolvedValue(1);

    await cancelOcrDocuments('  batch-tab-a  ');

    expect(mockInvoke).toHaveBeenCalledWith('ocr_cancel', { batchId: 'batch-tab-a' });
  });

  it('cancelOcrDocuments is a no-op when given an empty or whitespace batchId', async () => {
    await cancelOcrDocuments('');
    await cancelOcrDocuments('   ');

    expect(mockInvoke).not.toHaveBeenCalled();
  });

  it('cancelOcrDocuments swallows invoke errors cleanly with sanitizedErr', async () => {
    const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {});
    mockInvoke.mockRejectedValue(new Error('/Users/doc/JohnDoe_labs.pdf failed'));

    await expect(cancelOcrDocuments('batch-err')).resolves.toBeUndefined();

    expect(warnSpy).toHaveBeenCalledWith('ocr_cancel failed:', 'unexpected error');
    warnSpy.mockRestore();
  });
});
