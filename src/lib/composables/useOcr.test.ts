import { describe, it, expect, beforeEach, vi } from 'vitest';
import { useOcr } from './useOcr.svelte';
import type { OcrFileStatus } from '../components/OcrDropZone.svelte';

// ── Mocks ───────────────────────────────────────────────────────────────────

const mockOcrDocuments = vi.fn();
const mockCancelOcrDocuments = vi.fn().mockResolvedValue(undefined);
const destroyCallbacks: Array<() => void> = [];

vi.mock('svelte', async (importOriginal) => {
  const actual = await importOriginal<typeof import('svelte')>();
  return {
    ...actual,
    onDestroy: (fn: () => void) => {
      destroyCallbacks.push(fn);
    },
  };
});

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
  destroyCallbacks.length = 0;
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

    // In-flight batch clear signals backend cancellation with that run's batchId.
    const d = deferred<Awaited<ReturnType<typeof mockOcrDocuments>>>();
    let capturedBatchId: string | undefined;
    mockOcrDocuments.mockImplementationOnce(
      (_paths: string[], opts?: { batchId?: string }) => {
        capturedBatchId = opts?.batchId;
        return d.promise;
      },
    );
    ocr.handleOcrFilesSelected(['/tmp/large-scan.pdf']);
    expect(ocr.ocrLoading).toBe(true);
    expect(capturedBatchId).toBeTruthy();

    ocr.clearOcr();
    expect(mockCancelOcrDocuments).toHaveBeenCalledTimes(1);
    expect(mockCancelOcrDocuments).toHaveBeenCalledWith(capturedBatchId);

    // Completed batch clear does not re-trigger ocr_cancel.
    mockOcrDocuments.mockResolvedValueOnce([result('done.pdf', 'ok')]);
    ocr.handleOcrFilesSelected(['/tmp/done.pdf']);
    await flush();
    expect(ocr.ocrLoading).toBe(false);

    ocr.clearOcr();
    expect(mockCancelOcrDocuments).toHaveBeenCalledTimes(1);
  });

  it('cross-tab isolation: clearing tab A cancels only tab A batch and leaves tab B undisturbed', async () => {
    const dA = deferred<Awaited<ReturnType<typeof mockOcrDocuments>>>();
    const dB = deferred<Awaited<ReturnType<typeof mockOcrDocuments>>>();
    const calls: Array<{ batchId?: string; signal?: AbortSignal }> = [];

    mockOcrDocuments
      .mockImplementationOnce((_paths: string[], opts?: { batchId?: string; signal?: AbortSignal }) => {
        calls.push({ batchId: opts?.batchId, signal: opts?.signal });
        return dA.promise;
      })
      .mockImplementationOnce((_paths: string[], opts?: { batchId?: string; signal?: AbortSignal }) => {
        calls.push({ batchId: opts?.batchId, signal: opts?.signal });
        return dB.promise;
      });

    const tabA = useOcr();
    const tabB = useOcr();

    tabA.handleOcrFilesSelected(['/tmp/tab-a.pdf']);
    tabB.handleOcrFilesSelected(['/tmp/tab-b.pdf']);

    expect(calls).toHaveLength(2);
    expect(calls[0].batchId).toBeTruthy();
    expect(calls[1].batchId).toBeTruthy();
    expect(calls[0].batchId).not.toBe(calls[1].batchId);

    // Cancel tab A — only tab A's batchId and signal are cancelled.
    tabA.clearOcr();
    expect(mockCancelOcrDocuments).toHaveBeenCalledTimes(1);
    expect(mockCancelOcrDocuments).toHaveBeenCalledWith(calls[0].batchId);
    expect(calls[0].signal?.aborted).toBe(true);
    expect(calls[1].signal?.aborted).toBe(false);
    expect(tabA.ocrLoading).toBe(false);
    expect(tabA.ocrFiles).toHaveLength(0);
    expect(tabB.ocrLoading).toBe(true);
    expect(tabB.ocrFiles).toHaveLength(1);

    // Tab A's backend cancellation rejects cleanly; tab B finishes normally.
    dA.reject({ kind: 'Cancelled', message: 'Operation cancelled' });
    dB.resolve([result('tab-b.pdf', 'Tab B clinical note')]);
    await flush();

    expect(tabA.ocrFiles).toHaveLength(0);
    expect(tabA.ocrLoading).toBe(false);
    expect(tabB.ocrLoading).toBe(false);
    expect(tabB.ocrFiles[0].status).toBe('done');
    expect(tabB.ocrText).toBe('--- tab-b.pdf ---\nTab B clinical note');
    expect(console.error).not.toHaveBeenCalled();
  });

  it('unmounting tab A cancels only tab A batch; shouldCancelOnDestroy: false preserves it', async () => {
    const dA = deferred<Awaited<ReturnType<typeof mockOcrDocuments>>>();
    const dB = deferred<Awaited<ReturnType<typeof mockOcrDocuments>>>();
    const dHandoff = deferred<Awaited<ReturnType<typeof mockOcrDocuments>>>();
    const batchIds: Array<string | undefined> = [];

    mockOcrDocuments
      .mockImplementationOnce((_p: string[], opts?: { batchId?: string }) => {
        batchIds.push(opts?.batchId);
        return dA.promise;
      })
      .mockImplementationOnce((_p: string[], opts?: { batchId?: string }) => {
        batchIds.push(opts?.batchId);
        return dB.promise;
      })
      .mockImplementationOnce((_p: string[], opts?: { batchId?: string }) => {
        batchIds.push(opts?.batchId);
        return dHandoff.promise;
      });

    const tabA = useOcr();
    const destroyA = destroyCallbacks.at(-1)!;
    const tabB = useOcr();
    const handoffTab = useOcr({ shouldCancelOnDestroy: () => false });
    const destroyHandoff = destroyCallbacks.at(-1)!;

    tabA.handleOcrFilesSelected(['/tmp/a.pdf']);
    tabB.handleOcrFilesSelected(['/tmp/b.pdf']);
    handoffTab.handleOcrFilesSelected(['/tmp/handoff.pdf']);

    // Unmounting handoffTab while shouldCancelOnDestroy() is false must NOT cancel.
    destroyHandoff();
    expect(mockCancelOcrDocuments).not.toHaveBeenCalled();

    // Unmounting tabA cancels ONLY tabA's batchId.
    destroyA();
    expect(mockCancelOcrDocuments).toHaveBeenCalledTimes(1);
    expect(mockCancelOcrDocuments).toHaveBeenCalledWith(batchIds[0]);
    expect(tabA.ocrLoading).toBe(false);
    expect(tabB.ocrLoading).toBe(true);

    dB.resolve([result('b.pdf', 'B still running')]);
    dHandoff.resolve([result('handoff.pdf', 'Handoff ok')]);
    await flush();
    expect(tabB.ocrText).toBe('--- b.pdf ---\nB still running');
    expect(handoffTab.ocrText).toBe('--- handoff.pdf ---\nHandoff ok');
  });

  it('multiple overlapping drops in one tab get distinct batchIds and clearOcr cancels all of them', async () => {
    const d1 = deferred<Awaited<ReturnType<typeof mockOcrDocuments>>>();
    const d2 = deferred<Awaited<ReturnType<typeof mockOcrDocuments>>>();
    const d3 = deferred<Awaited<ReturnType<typeof mockOcrDocuments>>>();
    const batchIds: Array<string | undefined> = [];

    mockOcrDocuments
      .mockImplementationOnce((_p: string[], opts?: { batchId?: string }) => {
        batchIds.push(opts?.batchId);
        return d1.promise;
      })
      .mockImplementationOnce((_p: string[], opts?: { batchId?: string }) => {
        batchIds.push(opts?.batchId);
        return d2.promise;
      })
      .mockImplementationOnce((_p: string[], opts?: { batchId?: string }) => {
        batchIds.push(opts?.batchId);
        return d3.promise;
      });

    const ocr = useOcr();
    ocr.handleOcrFilesSelected(['/tmp/first.pdf']);
    ocr.handleOcrFilesSelected(['/tmp/second.pdf']);

    ocr.clearOcr();
    expect(mockCancelOcrDocuments).toHaveBeenCalledTimes(2);
    expect(mockCancelOcrDocuments).toHaveBeenNthCalledWith(1, batchIds[0]);
    expect(mockCancelOcrDocuments).toHaveBeenNthCalledWith(2, batchIds[1]);

    // A new run started immediately gets a distinct batchId unaffected by prior cancels.
    ocr.handleOcrFilesSelected(['/tmp/third.pdf']);
    expect(batchIds[2]).toBeTruthy();
    expect(batchIds[2]).not.toBe(batchIds[0]);
    expect(batchIds[2]).not.toBe(batchIds[1]);

    d1.reject({ kind: 'Cancelled', message: 'cancelled' });
    d2.reject({ kind: 'Cancelled', message: 'cancelled' });
    d3.resolve([result('third.pdf', 'fresh run')]);
    await flush();

    expect(ocr.ocrLoading).toBe(false);
    expect(ocr.ocrText).toBe('--- third.pdf ---\nfresh run');
  });

  it('removing all loading chips of one batch cancels only that batch without affecting another', async () => {
    const d1 = deferred<Awaited<ReturnType<typeof mockOcrDocuments>>>();
    const d2 = deferred<Awaited<ReturnType<typeof mockOcrDocuments>>>();
    const calls: Array<{ batchId?: string; signal?: AbortSignal }> = [];

    mockOcrDocuments
      .mockImplementationOnce((_p: string[], opts?: { batchId?: string; signal?: AbortSignal }) => {
        calls.push({ batchId: opts?.batchId, signal: opts?.signal });
        return d1.promise;
      })
      .mockImplementationOnce((_p: string[], opts?: { batchId?: string; signal?: AbortSignal }) => {
        calls.push({ batchId: opts?.batchId, signal: opts?.signal });
        return d2.promise;
      });

    const ocr = useOcr();
    ocr.handleOcrFilesSelected(['/tmp/a1.pdf', '/tmp/a2.pdf']);
    ocr.handleOcrFilesSelected(['/tmp/b.pdf']);

    const a1Id = ocr.ocrFiles.find((f) => f.filename === 'a1.pdf')!.id;
    const a2Id = ocr.ocrFiles.find((f) => f.filename === 'a2.pdf')!.id;

    // Removing only 1 of 2 chips in batch 1 must NOT cancel batch 1 yet.
    ocr.handleRemoveOcrFile(a1Id);
    expect(mockCancelOcrDocuments).not.toHaveBeenCalled();
    expect(calls[0].signal?.aborted).toBe(false);

    // Removing the last remaining chip of batch 1 cancels ONLY batch 1.
    ocr.handleRemoveOcrFile(a2Id);
    expect(mockCancelOcrDocuments).toHaveBeenCalledTimes(1);
    expect(mockCancelOcrDocuments).toHaveBeenCalledWith(calls[0].batchId);
    expect(calls[0].signal?.aborted).toBe(true);
    expect(calls[1].signal?.aborted).toBe(false);
    expect(ocr.ocrLoading).toBe(true);

    // Batch 1 rejection is ignored silently; batch 2 resolves cleanly.
    d1.reject({ kind: 'Cancelled', message: 'cancelled' });
    d2.resolve([result('b.pdf', 'still works')]);
    await flush();

    expect(ocr.ocrLoading).toBe(false);
    expect(ocr.ocrFiles).toHaveLength(1);
    expect(ocr.ocrText).toBe('--- b.pdf ---\nstill works');
    expect(console.error).not.toHaveBeenCalled();
  });

  it('handles backend Cancelled TauriError and DOM AbortError cleanly without error logging', async () => {
    const ocr = useOcr();

    mockOcrDocuments.mockRejectedValueOnce({ kind: 'Cancelled', message: 'Operation cancelled' });
    ocr.handleOcrFilesSelected(['/tmp/tauri-cancel.pdf']);
    await flush();
    expect(ocr.ocrFiles[0].status).toBe('error');
    expect(ocr.ocrFiles[0].error).toBe('Cancelled');
    expect(ocr.ocrLoading).toBe(false);

    const abortErr = new Error('The operation was aborted');
    abortErr.name = 'AbortError';
    mockOcrDocuments.mockRejectedValueOnce(abortErr);
    ocr.handleOcrFilesSelected(['/tmp/dom-abort.pdf']);
    await flush();
    const domChip = ocr.ocrFiles.find((f) => f.filename === 'dom-abort.pdf');
    expect(domChip?.status).toBe('error');
    expect(domChip?.error).toBe('Cancelled');
    expect(ocr.ocrLoading).toBe(false);
    expect(console.error).not.toHaveBeenCalled();
  });
});
