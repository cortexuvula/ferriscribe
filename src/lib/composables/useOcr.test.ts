import { describe, it, expect, beforeEach, vi } from 'vitest';
import { useOcr } from './useOcr.svelte';
import type { OcrFileStatus } from '../components/OcrDropZone.svelte';

// ── Mocks ───────────────────────────────────────────────────────────────────

const mockOcrDocuments = vi.fn();
const mockCancelOcrDocuments = vi.fn().mockResolvedValue(undefined);

vi.mock('../api/ocr', () => ({
  ocrDocuments: (...args: unknown[]) => mockOcrDocuments(...args),
  cancelOcrDocuments: (...args: unknown[]) => mockCancelOcrDocuments(...args),
}));

vi.mock('../api/invokeWithOfflineHandling', () => ({
  OfflineCancelled: class OfflineCancelled extends Error {},
}));

// ── Fixtures ────────────────────────────────────────────────────────────────

interface Deferred<T> {
  promise: Promise<T>;
  resolve: (v: T) => void;
  reject: (e: unknown) => void;
}

function deferred<T>(): Deferred<T> {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function result(filename: string, text: string, page_count = 1) {
  return { filename, text, page_count };
}

/** Let the async handler run past its `await ocrDocuments(...)` continuation. */
async function flush() {
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();
}

beforeEach(() => {
  vi.clearAllMocks();
  vi.spyOn(console, 'error').mockImplementation(() => {});
});

// ── Tests ───────────────────────────────────────────────────────────────────

describe('useOcr', () => {
  it('adds loading chips immediately and maps results back by filename', async () => {
    mockOcrDocuments.mockResolvedValue([
      result('a.pdf', 'text A', 3),
      result('missing.pdf', 'never matched'),
    ]);
    const ocr = useOcr();

    ocr.handleOcrFilesSelected(['/tmp/a.pdf']);
    expect(ocr.ocrFiles).toHaveLength(1);
    expect(ocr.ocrFiles[0].status).toBe('loading');
    expect(ocr.ocrLoading).toBe(true);

    await flush();
    expect(ocr.ocrLoading).toBe(false);
    const a = ocr.ocrFiles.find((f) => f.filename === 'a.pdf');
    expect(a?.status).toBe('done');
    expect(a?.pageCount).toBe(3);
    expect(ocr.ocrText).toBe('--- a.pdf ---\ntext A');
  });

  it('marks chips without a matching result as error', async () => {
    mockOcrDocuments.mockResolvedValue([result('a.pdf', 'text A')]);
    const ocr = useOcr();

    ocr.handleOcrFilesSelected(['/tmp/a.pdf', '/tmp/b.pdf']);
    await flush();

    const b = ocr.ocrFiles.find((f) => f.filename === 'b.pdf');
    expect(b?.status).toBe('error');
  });

  it('deduplicates repeated paths in one selection', async () => {
    mockOcrDocuments.mockResolvedValue([result('a.pdf', 'x')]);
    const ocr = useOcr();

    ocr.handleOcrFilesSelected(['/tmp/a.pdf', '/tmp/a.pdf']);
    expect(ocr.ocrFiles).toHaveLength(1);
  });

  it('PHI guard: a stale success after clearOcr() cannot write state', async () => {
    const d = deferred<Awaited<ReturnType<typeof mockOcrDocuments>>>();
    mockOcrDocuments.mockReturnValue(d.promise);
    const ocr = useOcr();

    ocr.handleOcrFilesSelected(['/tmp/a.pdf']);
    expect(ocr.ocrFiles).toHaveLength(1);

    // Patient switch: clears state and bumps the batch token.
    ocr.clearOcr();
    expect(ocr.ocrFiles).toHaveLength(0);

    // The in-flight OCR for the PREVIOUS patient resolves late — its
    // callback must be invalidated, not merged into the new context.
    d.resolve([result('a.pdf', 'PATIENT A PHI')]);
    await flush();

    expect(ocr.ocrFiles).toHaveLength(0);
    expect(ocr.ocrText).toBe('');
    expect(ocr.ocrLoading).toBe(false);
  });

  it('PHI guard: a stale failure after clearOcr() cannot write state', async () => {
    const d = deferred<Awaited<ReturnType<typeof mockOcrDocuments>>>();
    mockOcrDocuments.mockReturnValue(d.promise);
    const ocr = useOcr();

    ocr.handleOcrFilesSelected(['/tmp/a.pdf']);
    ocr.clearOcr();
    d.reject(new Error('boom'));
    await flush();

    expect(ocr.ocrFiles).toHaveLength(0);
  });

  it('concurrent drops share the batch token and merge their chips', async () => {
    const d1 = deferred<Awaited<ReturnType<typeof mockOcrDocuments>>>();
    const d2 = deferred<Awaited<ReturnType<typeof mockOcrDocuments>>>();
    mockOcrDocuments.mockReturnValueOnce(d1.promise).mockReturnValueOnce(d2.promise);
    const ocr = useOcr();

    ocr.handleOcrFilesSelected(['/tmp/a.pdf']);
    ocr.handleOcrFilesSelected(['/tmp/b.pdf']); // second drop while first in flight
    expect(ocr.ocrFiles).toHaveLength(2);
    expect(ocr.ocrFiles.every((f: OcrFileStatus) => f.status === 'loading')).toBe(true);

    d1.resolve([result('a.pdf', 'text A')]);
    await flush();
    expect(ocr.ocrFiles.find((f) => f.filename === 'a.pdf')?.status).toBe('done');
    expect(ocr.ocrFiles.find((f) => f.filename === 'b.pdf')?.status).toBe('loading');
    expect(ocr.ocrLoading).toBe(true); // only clears when no batch remains

    d2.resolve([result('b.pdf', 'text B')]);
    await flush();
    expect(ocr.ocrFiles.every((f) => f.status === 'done')).toBe(true);
    expect(ocr.ocrLoading).toBe(false);
    expect(ocr.ocrText).toBe('--- a.pdf ---\ntext A\n\n--- b.pdf ---\ntext B');
  });

  it('a non-offline rejection marks only that batch’s chips as error', async () => {
    mockOcrDocuments.mockRejectedValue(new Error('provider down'));
    const ocr = useOcr();

    ocr.handleOcrFilesSelected(['/tmp/a.pdf']);
    await flush();

    expect(ocr.ocrFiles[0].status).toBe('error');
    expect(ocr.ocrLoading).toBe(false);
    expect(console.error).toHaveBeenCalled();
  });

  it('an OfflineCancelled rejection is not logged as an error and explains cancellation', async () => {
    const { OfflineCancelled } = await import('../api/invokeWithOfflineHandling');
    mockOcrDocuments.mockRejectedValue(new OfflineCancelled('cancel'));
    const ocr = useOcr();

    ocr.handleOcrFilesSelected(['/tmp/a.pdf']);
    await flush();

    expect(ocr.ocrFiles[0].status).toBe('error');
    expect(ocr.ocrFiles[0].error).toBe('Cancelled (server offline)');
    expect(console.error).not.toHaveBeenCalled();
  });

  it('manual text edits override the derived text until a file is removed', async () => {
    mockOcrDocuments.mockResolvedValue([result('a.pdf', 'text A'), result('b.pdf', 'text B')]);
    const ocr = useOcr();
    ocr.handleOcrFilesSelected(['/tmp/a.pdf', '/tmp/b.pdf']);
    await flush();

    ocr.handleOcrTextChange('edited text');
    expect(ocr.ocrTextDisplay).toBe('edited text');

    // Removing a file discards the override and rebuilds from remaining chips.
    const bId = ocr.ocrFiles.find((f) => f.filename === 'b.pdf')!.id;
    ocr.handleRemoveOcrFile(bId);
    expect(ocr.ocrTextDisplay).toBe('--- a.pdf ---\ntext A');
  });

  it('clearOcr resets files, text, and the override', async () => {
    mockOcrDocuments.mockResolvedValue([result('a.pdf', 'text A')]);
    const ocr = useOcr();
    ocr.handleOcrFilesSelected(['/tmp/a.pdf']);
    await flush();
    ocr.handleOcrTextChange('edited');

    ocr.clearOcr();
    expect(ocr.ocrFiles).toHaveLength(0);
    expect(ocr.ocrText).toBe('');
    expect(ocr.ocrTextDisplay).toBe('');
  });

  it('P2-27: clearOcr immediately resets ocrLoading while an invalidated batch is still in flight', async () => {
    const d1 = deferred<Awaited<ReturnType<typeof mockOcrDocuments>>>();
    const d2 = deferred<Awaited<ReturnType<typeof mockOcrDocuments>>>();
    mockOcrDocuments.mockReturnValueOnce(d1.promise).mockReturnValueOnce(d2.promise);
    const ocr = useOcr();

    ocr.handleOcrFilesSelected(['/tmp/slow-patient-a.pdf']);
    expect(ocr.ocrLoading).toBe(true);

    // Patient switch while patient A's OCR is still pending: ocrLoading MUST
    // clear immediately so waitForOcrSettled() does not block patient B for 60s.
    ocr.clearOcr();
    expect(ocr.ocrLoading).toBe(false);
    expect(ocr.ocrFiles).toHaveLength(0);

    // Patient B starts a new batch; patient A's stale promise settling must not
    // clear patient B's ocrLoading flag.
    ocr.handleOcrFilesSelected(['/tmp/patient-b.pdf']);
    expect(ocr.ocrLoading).toBe(true);

    d1.resolve([result('slow-patient-a.pdf', 'PATIENT A PHI')]);
    await flush();
    expect(ocr.ocrLoading).toBe(true);
    expect(ocr.ocrFiles).toHaveLength(1);
    expect(ocr.ocrFiles[0].filename).toBe('patient-b.pdf');

    d2.resolve([result('patient-b.pdf', 'PATIENT B TEXT')]);
    await flush();
    expect(ocr.ocrLoading).toBe(false);
    expect(ocr.ocrText).toBe('--- patient-b.pdf ---\nPATIENT B TEXT');
  });

  it('M2: same-basename files in one batch match by path without colliding (even out of order)', async () => {
    mockOcrDocuments.mockResolvedValue([
      { filename: 'labs.pdf', path: '/dirB/labs.pdf', text: 'Folder B labs', page_count: 2 },
      { filename: 'labs.pdf', path: '/dirA/labs.pdf', text: 'Folder A labs', page_count: 1 },
    ]);
    const ocr = useOcr();

    ocr.handleOcrFilesSelected(['/dirA/labs.pdf', '/dirB/labs.pdf']);
    await flush();

    expect(ocr.ocrFiles).toHaveLength(2);
    const chipA = ocr.ocrFiles.find((f) => f.path === '/dirA/labs.pdf');
    const chipB = ocr.ocrFiles.find((f) => f.path === '/dirB/labs.pdf');
    expect(chipA?.text).toBe('Folder A labs');
    expect(chipB?.text).toBe('Folder B labs');
  });

  it('M2: same-basename files in one batch fall back to FIFO queue when paths are omitted or canonicalized', async () => {
    mockOcrDocuments.mockResolvedValue([
      {
        filename: 'labs.pdf',
        path: '/private/var/dirA/labs.pdf',
        text: 'First labs',
        page_count: 1,
      },
      {
        filename: 'labs.pdf',
        path: '/private/var/dirB/labs.pdf',
        text: 'Second labs',
        page_count: 3,
      },
    ]);
    const ocr = useOcr();

    ocr.handleOcrFilesSelected(['/var/dirA/labs.pdf', '/var/dirB/labs.pdf']);
    await flush();

    expect(ocr.ocrFiles[0].text).toBe('First labs');
    expect(ocr.ocrFiles[1].text).toBe('Second labs');
  });

  it('M1: OcrPageResult with error marks chip as error and excludes it from ocrText', async () => {
    mockOcrDocuments.mockResolvedValue([
      {
        filename: 'good.pdf',
        path: '/tmp/good.pdf',
        text: 'Valid labs',
        page_count: 2,
        error: null,
      },
      {
        filename: 'huge.pdf',
        path: '/tmp/huge.pdf',
        text: '',
        page_count: 0,
        error: 'File too large (120 MB)',
      },
    ]);
    const ocr = useOcr();

    ocr.handleOcrFilesSelected(['/tmp/good.pdf', '/tmp/huge.pdf']);
    await flush();

    const good = ocr.ocrFiles.find((f) => f.filename === 'good.pdf');
    const huge = ocr.ocrFiles.find((f) => f.filename === 'huge.pdf');
    expect(good?.status).toBe('done');
    expect(huge?.status).toBe('error');
    expect(huge?.error).toBe('File too large (120 MB)');
    expect(ocr.ocrText).toBe('--- good.pdf ---\nValid labs');
  });

  it('exposes ocrTextOverride getter for edited preview propagation', async () => {
    mockOcrDocuments.mockResolvedValue([result('note.pdf', '100 mg')]);
    const ocr = useOcr();

    ocr.handleOcrFilesSelected(['/tmp/note.pdf']);
    await flush();
    expect(ocr.ocrTextOverride).toBeNull();

    ocr.handleOcrTextChange('--- note.pdf ---\n10 mg');
    expect(ocr.ocrTextOverride).toBe('--- note.pdf ---\n10 mg');

    ocr.clearOcr();
    expect(ocr.ocrTextOverride).toBeNull();
  });

  it('preserves manual PHI redactions when dismissing an unrelated error chip', async () => {
    mockOcrDocuments.mockResolvedValue([
      { filename: 'consult.pdf', path: '/tmp/consult.pdf', text: 'John Doe - Metformin 1000 mg', page_count: 1, error: null },
      { filename: 'bad.pdf', path: '/tmp/bad.pdf', text: '', page_count: 0, error: 'Corrupt PDF' },
    ]);
    const ocr = useOcr();
    ocr.handleOcrFilesSelected(['/tmp/consult.pdf', '/tmp/bad.pdf']);
    await flush();

    ocr.handleOcrTextChange('--- consult.pdf ---\n[REDACTED] - Metformin 500 mg');
    const badId = ocr.ocrFiles.find((f) => f.filename === 'bad.pdf')!.id;
    ocr.handleRemoveOcrFile(badId);

    expect(ocr.ocrTextOverride).toBe('--- consult.pdf ---\n[REDACTED] - Metformin 500 mg');
    expect(ocr.ocrTextDisplay).toBe('--- consult.pdf ---\n[REDACTED] - Metformin 500 mg');
  });

  it('reconciles manual PHI redactions into done chips when adding a new file or removing another done file', async () => {
    mockOcrDocuments
      .mockResolvedValueOnce([
        result('consult.pdf', '--- Page 1 ---\nJohn Doe - Metformin 1000 mg\n\n--- Page 2 ---\nFollow up'),
      ])
      .mockResolvedValueOnce([result('labs.pdf', 'CBC normal')]);
    const ocr = useOcr();

    ocr.handleOcrFilesSelected(['/tmp/consult.pdf']);
    await flush();

    // Redact patient name and correct dosage in consult.pdf.
    ocr.handleOcrTextChange(
      '--- consult.pdf ---\n--- Page 1 ---\n[REDACTED] - Metformin 500 mg\n\n--- Page 2 ---\nFollow up',
    );

    // Dropping labs.pdf must preserve consult.pdf's redaction & Page markers.
    ocr.handleOcrFilesSelected(['/tmp/labs.pdf']);
    await flush();

    expect(ocr.ocrTextDisplay).toContain('[REDACTED] - Metformin 500 mg');
    expect(ocr.ocrTextDisplay).not.toContain('John Doe');
    expect(ocr.ocrTextDisplay).toContain('--- Page 1 ---');
    expect(ocr.ocrTextDisplay).toContain('--- labs.pdf ---\nCBC normal');

    // Editing structured multi-file preview and removing labs.pdf keeps consult.pdf's edit.
    ocr.handleOcrTextChange(
      '--- consult.pdf ---\n--- Page 1 ---\n[REDACTED] - Metformin 250 mg\n\n--- labs.pdf ---\nCBC normal',
    );
    const labsId = ocr.ocrFiles.find((f) => f.filename === 'labs.pdf')!.id;
    ocr.handleRemoveOcrFile(labsId);
    expect(ocr.ocrTextDisplay).toBe('--- consult.pdf ---\n--- Page 1 ---\n[REDACTED] - Metformin 250 mg');
  });

  it('clearOcr() aborts the epoch AbortSignal forwarded to ocrDocuments', async () => {
    const d = deferred<Awaited<ReturnType<typeof mockOcrDocuments>>>();
    let capturedSignal: AbortSignal | undefined;
    mockOcrDocuments.mockImplementation((_paths: string[], opts?: { signal?: AbortSignal }) => {
      capturedSignal = opts?.signal;
      return d.promise;
    });
    const ocr = useOcr();

    ocr.handleOcrFilesSelected(['/tmp/patient-a.pdf']);
    expect(capturedSignal).toBeDefined();
    expect(capturedSignal?.aborted).toBe(false);

    ocr.clearOcr();
    expect(capturedSignal?.aborted).toBe(true);

    // A subsequent batch receives a fresh non-aborted signal.
    let secondSignal: AbortSignal | undefined;
    mockOcrDocuments.mockImplementation((_paths: string[], opts?: { signal?: AbortSignal }) => {
      secondSignal = opts?.signal;
      return Promise.resolve([result('patient-b.pdf', 'ok')]);
    });
    ocr.handleOcrFilesSelected(['/tmp/patient-b.pdf']);
    expect(secondSignal?.aborted).toBe(false);
    await flush();
  });

  it('clearOcr() invokes cancelOcrDocuments only when an OCR batch is in flight', async () => {
    const ocr = useOcr();

    // Idle clear does not spam ocr_cancel IPC.
    ocr.clearOcr();
    expect(mockCancelOcrDocuments).not.toHaveBeenCalled();

    // In-flight batch clear signals backend cancellation.
    const d = deferred<Awaited<ReturnType<typeof mockOcrDocuments>>>();
    mockOcrDocuments.mockReturnValueOnce(d.promise);
    ocr.handleOcrFilesSelected(['/tmp/large-scan.pdf']);
    expect(ocr.ocrLoading).toBe(true);

    ocr.clearOcr();
    expect(mockCancelOcrDocuments).toHaveBeenCalledTimes(1);

    // Completed batch clear does not re-trigger ocr_cancel.
    mockOcrDocuments.mockResolvedValueOnce([result('done.pdf', 'ok')]);
    ocr.handleOcrFilesSelected(['/tmp/done.pdf']);
    await flush();
    expect(ocr.ocrLoading).toBe(false);

    ocr.clearOcr();
    expect(mockCancelOcrDocuments).toHaveBeenCalledTimes(1);
  });
});
