import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';

// ── Mocks ───────────────────────────────────────────────────────────────────

const mockGenerateLetterFromDocument = vi.fn();
const mockCancelLetterWriter = vi.fn();
const mockOcrDocuments = vi.fn();
const mockWriteText = vi.fn(async () => {});
const mockUnlisten = vi.fn();
let progressCallback: ((event: { payload: unknown }) => void) | null = null;
const mockListen = vi.fn(async (_event: string, cb: (event: { payload: unknown }) => void) => {
  progressCallback = cb;
  return mockUnlisten;
});

vi.mock('@tauri-apps/api/event', () => ({
  listen: (...args: unknown[]) => mockListen(...(args as [string, (e: { payload: unknown }) => void])),
}));

vi.mock('@tauri-apps/plugin-clipboard-manager', () => ({
  writeText: (...args: unknown[]) => mockWriteText(...(args as [])),
}));

vi.mock('../api/generation', () => ({
  generateLetterFromDocument: (...args: unknown[]) => mockGenerateLetterFromDocument(...args),
  cancelLetterWriter: (...args: unknown[]) => mockCancelLetterWriter(...args),
}));

vi.mock('../api/ocr', () => ({
  ocrDocuments: (...args: unknown[]) => mockOcrDocuments(...args),
  cancelOcrDocuments: vi.fn().mockResolvedValue(undefined),
}));

const { letterWriter } = await import('./letterWriter.svelte');

// ── Tests ───────────────────────────────────────────────────────────────────

describe('LetterWriterStore', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    progressCallback = null;
    letterWriter.handleClearAll();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('cannot generate with no source text', () => {
    expect(letterWriter.documentText).toBe('');
    expect(letterWriter.canGenerate).toBe(false);
  });

  it('whitespace-only pasted text does not enable generation', () => {
    letterWriter.pastedText = '   \n\t  ';
    expect(letterWriter.documentText).toBe('');
    expect(letterWriter.canGenerate).toBe(false);
  });

  it('blocks generation while OCR is still loading even if pasted text is present', async () => {
    let resolveOcr!: (value: unknown) => void;
    mockOcrDocuments.mockReturnValue(new Promise((r) => (resolveOcr = r)));

    letterWriter.pastedText = 'Existing pasted text';
    expect(letterWriter.canGenerate).toBe(true);

    const ocrPromise = letterWriter.ocr.handleOcrFilesSelected(['/tmp/scan.pdf']);
    expect(letterWriter.ocr.ocrLoading).toBe(true);
    expect(letterWriter.canGenerate).toBe(false);

    resolveOcr([{ filename: 'scan.pdf', text: 'OCR body', page_count: 1 }]);
    await ocrPromise;
    expect(letterWriter.ocr.ocrLoading).toBe(false);
    expect(letterWriter.canGenerate).toBe(true);
  });

  it('pasted text alone is the source document', async () => {
    letterWriter.pastedText = '  Patient referred for echo.  ';
    mockGenerateLetterFromDocument.mockResolvedValue('Dear Dr. Smith,');

    expect(letterWriter.documentText).toBe('Patient referred for echo.');
    expect(letterWriter.canGenerate).toBe(true);

    await letterWriter.handleGenerate();

    expect(mockGenerateLetterFromDocument).toHaveBeenCalledWith(
      'Patient referred for echo.',
      expect.objectContaining({ tone: 'Formal' }),
    );
    expect(letterWriter.output).toBe('Dear Dr. Smith,');
    expect(letterWriter.generating).toBe(false);
    expect(letterWriter.error).toBeNull();
    expect(mockUnlisten).toHaveBeenCalledTimes(1);
  });

  it('OCR text alone remains the source document', async () => {
    letterWriter.ocr.handleOcrTextChange('--- report.pdf ---\nLab results attached.');
    mockGenerateLetterFromDocument.mockResolvedValue('letter');

    expect(letterWriter.documentText).toBe('--- report.pdf ---\nLab results attached.');

    await letterWriter.handleGenerate();

    expect(mockGenerateLetterFromDocument).toHaveBeenCalledWith(
      '--- report.pdf ---\nLab results attached.',
      expect.anything(),
    );
  });

  it('joins OCR text and pasted text into one source document', async () => {
    letterWriter.ocr.handleOcrTextChange('--- report.pdf ---\nLab results attached.');
    letterWriter.pastedText = 'Also mention the follow-up plan.';
    mockGenerateLetterFromDocument.mockResolvedValue('letter');

    expect(letterWriter.documentText).toBe(
      '--- report.pdf ---\nLab results attached.\n\nAlso mention the follow-up plan.',
    );

    await letterWriter.handleGenerate();

    expect(mockGenerateLetterFromDocument).toHaveBeenCalledWith(
      '--- report.pdf ---\nLab results attached.\n\nAlso mention the follow-up plan.',
      expect.anything(),
    );
  });

  it('tracks live thinking and streaming progress events and cleans up listener on completion', async () => {
    let resolveGen!: (v: string) => void;
    mockGenerateLetterFromDocument.mockReturnValue(new Promise<string>((r) => (resolveGen = r)));

    letterWriter.pastedText = 'source notes';
    const genPromise = letterWriter.handleGenerate();

    await vi.waitFor(() => expect(progressCallback).not.toBeNull());
    expect(letterWriter.progressText).toBe('Preparing…');

    progressCallback!({ payload: { phase: 'thinking', thinkingTokens: 42 } });
    expect(letterWriter.progressText).toBe('Thinking… 42 tokens');

    progressCallback!({ payload: { phase: 'streaming', tokensGenerated: 100, elapsedMs: 2000 } });
    expect(letterWriter.progressText).toBe('Writing… 100 tokens · 50.0 tok/s');

    resolveGen('Final letter');
    await genPromise;

    expect(letterWriter.generating).toBe(false);
    expect(letterWriter.progress).toBeNull();
    expect(letterWriter.progressText).toBeNull();
    expect(mockUnlisten).toHaveBeenCalledTimes(1);
  });

  it('cancels an in-flight generation via cancelLetterWriter without setting an error banner', async () => {
    let rejectGen!: (err: unknown) => void;
    mockGenerateLetterFromDocument.mockReturnValue(
      new Promise<string>((_r, rej) => (rejectGen = rej)),
    );
    mockCancelLetterWriter.mockResolvedValue(true);

    letterWriter.pastedText = 'source notes';
    letterWriter.output = 'Previous manual draft';
    const genPromise = letterWriter.handleGenerate();

    await vi.waitFor(() => expect(letterWriter.generating).toBe(true));

    await letterWriter.handleCancel();
    expect(mockCancelLetterWriter).toHaveBeenCalledTimes(1);
    expect(letterWriter.cancelling).toBe(true);
    expect(letterWriter.progressText).toBe('Cancelling…');

    rejectGen({ kind: 'Cancelled', message: 'Letter generation cancelled' });
    await genPromise;

    expect(letterWriter.generating).toBe(false);
    expect(letterWriter.cancelling).toBe(false);
    expect(letterWriter.error).toBeNull();
    expect(letterWriter.output).toBe('Previous manual draft');
    expect(mockUnlisten).toHaveBeenCalledTimes(1);
  });

  it('handleClearAll resets pasted text, copyStatus, and cancels pending copy reset timer', async () => {
    vi.useFakeTimers();
    letterWriter.pastedText = 'some pasted content';
    letterWriter.output = 'Generated letter';

    await letterWriter.handleCopy();
    expect(letterWriter.copyStatus).toBe('copied');

    letterWriter.handleClearAll();
    expect(letterWriter.pastedText).toBe('');
    expect(letterWriter.output).toBe('');
    expect(letterWriter.copyStatus).toBe('idle');
    expect(letterWriter.canGenerate).toBe(false);

    // Advance past the 2000ms timer: cancelled timer must not disturb a subsequent copy.
    letterWriter.output = 'New letter';
    await letterWriter.handleCopy();
    expect(letterWriter.copyStatus).toBe('copied');
    vi.advanceTimersByTime(1000);
    expect(letterWriter.copyStatus).toBe('copied');
  });

  it('captures generation errors and cleans up progress listener', async () => {
    letterWriter.pastedText = 'source';
    mockGenerateLetterFromDocument.mockRejectedValue(new Error('boom'));

    await letterWriter.handleGenerate();

    expect(letterWriter.output).toBe('');
    expect(letterWriter.generating).toBe(false);
    expect(letterWriter.error).toContain('boom');
    expect(mockUnlisten).toHaveBeenCalledTimes(1);
  });
});
