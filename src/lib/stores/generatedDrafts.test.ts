// @vitest-environment jsdom
/**
 * generatedDrafts store — Stage17 E2 conflict-draft review state (W1).
 *
 * Facts pinned:
 *   - load() lists drafts for the SELECTED recording and keeps only
 *     reviewable entries (unapplied + preservation_failed).
 *   - apply() is revision-qualified: the expected identity comes from the
 *     live frontier, a client operationId is minted, and an `applied`
 *     result toasts success + refreshes through selectRecording; a
 *     `conflict` result toasts the intervening-edit message and refreshes
 *     WITHOUT claiming success.
 *   - dismiss() and retrySave() call their backend commands with the
 *     right ids and reload the list.
 */
import { describe, it, expect, vi, beforeEach } from 'vitest';

const listMock = vi.fn(async (..._a: any[]): Promise<any[]> => []);
const detailMock = vi.fn(async (..._a: any[]): Promise<unknown> => null);
const applyApiMock = vi.fn(
  async (..._a: any[]): Promise<any> => ({ status: 'applied', operationId: 'op-1', resultGeneration: '5' }),
);
const dismissApiMock = vi.fn(async (..._a: any[]): Promise<string> => 'dismissed');
const retryApiMock = vi.fn(async (..._a: any[]): Promise<any> => ({ draftId: 'd-1' }));
const discardRetryApiMock = vi.fn(async (..._a: unknown[]): Promise<boolean> => true);

vi.mock('../api/generatedDrafts', () => ({
  listGeneratedDrafts: (...a: any[]) => listMock(...a),
  getGeneratedDraft: (...a: any[]) => detailMock(...a),
  applyGeneratedDraft: (...a: any[]) => applyApiMock(...a),
  dismissGeneratedDraft: (...a: any[]) => dismissApiMock(...a),
  retryPreserveGeneratedDraft: (...a: any[]) => retryApiMock(...a),
  discardRetryGeneratedDraft: (...a: unknown[]) => discardRetryApiMock(...a),
  ackProducerPublishRendezvous: vi.fn(async () => true),
}));

const selectRecordingMock = vi.fn(async (..._a: any[]): Promise<void> => {});
const selected = { id: 'rec-1' };
vi.mock('./recordings.svelte', () => ({
  recordings: {
    get selectedRecording() {
      return selected;
    },
    load: vi.fn(async () => {}),
  },
  selectRecording: (id: string) => selectRecordingMock(id),
}));

const readIdentityMock = vi.fn(async (..._a: any[]): Promise<any> => ({
  appEpoch: 'epoch-1',
  sessionId: 'sess-1',
  recordingId: 'rec-1',
  incarnation: 'inc-1',
  generations: { transcript: '1', soap_note: '4' },
}));
vi.mock('./editorFrontier', () => ({
  editorFrontier: {
    identity: () => ({ incarnation: 'inc-1', generations: { soap_note: '4' } }),
    capture: () => ({}), matches: () => true, value: (_t: unknown, value: string) => value,
    readIdentity: (...a: any[]) => readIdentityMock(...a),
  },
}));
vi.mock('./editLedger.svelte', () => ({ editLedger: { needsAttention: () => false, savedReceipt: () => undefined } }));

const successToast = vi.fn();
const errorToast = vi.fn();
vi.mock('./toasts.svelte', () => ({
  toasts: {
    success: (...a: any[]) => successToast(...a),
    error: (...a: any[]) => errorToast(...a),
  },
}));
vi.mock('../api/logging', () => ({
  log: { info: vi.fn(), warn: vi.fn(), error: vi.fn(), debug: vi.fn() },
}));

import { generatedDrafts } from './generatedDrafts.svelte';
import { editorFrontier } from './editorFrontier';
import type { DraftSummary } from '../api/generatedDrafts';

function draft(overrides: Partial<DraftSummary>): DraftSummary {
  return {
    draftId: 'd-1',
    jobId: 'job-1',
    recordingId: 'rec-1',
    field: 'soap_note',
    docType: 'soap',
    bodyPreview: 'preview',
    conflictReason: 'target_modified_since_start',
    lifecycleState: 'unapplied',
    source: 'db',
    createdAt: '2026-11-15T00:00:00Z',
    resolvedAt: null,
    capturedTargetGeneration: '3',
    observedTargetGeneration: '4',
    providerName: 'ollama',
    modelName: 'llama3',
    ...overrides,
  };
}

beforeEach(() => {
  vi.clearAllMocks();
  selected.id = 'rec-1';
  (editorFrontier as any).identity = () => ({ incarnation: 'inc-1', generations: { soap_note: '4' } });
  generatedDrafts.resetForTests();
});

describe('generatedDrafts store — load/reviewable', () => {
  it('loads drafts for the selected recording and exposes reviewable entries', async () => {
    listMock.mockResolvedValue([
      draft({}),
      draft({ lifecycleState: 'applied', draftId: 'd-2', jobId: 'job-2' }),
      draft({ lifecycleState: 'preservation_failed', source: 'retry_memory', jobId: 'job-3', draftId: '' }),
    ]);
    await generatedDrafts.load();
    expect(listMock).toHaveBeenCalledWith('rec-1', false);
    expect(generatedDrafts.reviewable).toHaveLength(2);
    expect(generatedDrafts.reviewable.map((d) => d.jobId)).toEqual(['job-1', 'job-3']);
  });

  it('keeps decimal-string generations untouched on the wire DTOs', async () => {
    listMock.mockResolvedValue([draft({ capturedTargetGeneration: '12', observedTargetGeneration: '13' })]);
    await generatedDrafts.load();
    expect(generatedDrafts.reviewable[0]?.capturedTargetGeneration).toBe('12');
    expect(generatedDrafts.reviewable[0]?.observedTargetGeneration).toBe('13');
  });
});

describe('generatedDrafts store — revision-qualified Apply', () => {
  it('applies with an inspected identity and a minted operationId, then refreshes', async () => {
    listMock.mockResolvedValue([draft({})]);
    await generatedDrafts.load();
    expect(generatedDrafts.inspect(generatedDrafts.reviewable[0]!)).not.toBeNull();
    await generatedDrafts.apply(generatedDrafts.reviewable[0]!);

    expect(applyApiMock).toHaveBeenCalledTimes(1);
    const req = applyApiMock.mock.calls[0]?.[0] as Record<string, unknown>;
    expect(req.draftId).toBe('d-1');
    expect(req.expectedRecordingId).toBe('rec-1');
    expect(req.expectedIncarnation).toBe('inc-1');
    expect(req.expectedField).toBe('soap_note');
    // Explicit inspection captured generation 4 as a decimal string.
    expect(req.expectedGeneration).toBe('4');
    expect(typeof req.operationId).toBe('string');
    expect((req.operationId as string).length).toBeGreaterThan(0);
    expect(successToast).toHaveBeenCalledWith('Draft applied');
    expect(selectRecordingMock).toHaveBeenCalledWith('rec-1');
  });

  it('a typed conflict toasts the intervening-edit message and refreshes without success', async () => {
    applyApiMock.mockResolvedValue({ status: 'conflict', message: 'Intervening edit detected', currentGeneration: '6' } as any);
    listMock.mockResolvedValue([draft({})]);
    await generatedDrafts.load();
    expect(generatedDrafts.inspect(generatedDrafts.reviewable[0]!)).not.toBeNull();
    await generatedDrafts.apply(generatedDrafts.reviewable[0]!);

    expect(successToast).not.toHaveBeenCalled();
    expect(errorToast).toHaveBeenCalledTimes(1);
    expect(String(errorToast.mock.calls[0][0])).toContain('Intervening edit');
    expect(selectRecordingMock).toHaveBeenCalledWith('rec-1');
  });

  it('an error result surfaces the backend message', async () => {
    applyApiMock.mockResolvedValue({ status: 'error', message: 'recording trashed' } as any);
    listMock.mockResolvedValue([draft({})]);
    await generatedDrafts.load();
    expect(generatedDrafts.inspect(generatedDrafts.reviewable[0]!)).not.toBeNull();
    await generatedDrafts.apply(generatedDrafts.reviewable[0]!);
    expect(errorToast).toHaveBeenCalledWith(expect.stringContaining('recording trashed'));
  });
});

describe('generatedDrafts store — dismiss and retry save', () => {
  it('dismiss calls the backend with the draft id and reloads', async () => {
    listMock.mockResolvedValue([draft({})]);
    await generatedDrafts.load();
    await generatedDrafts.dismiss(generatedDrafts.reviewable[0]!);
    expect(dismissApiMock).toHaveBeenCalledWith('d-1');
    expect(listMock).toHaveBeenCalledTimes(2); // initial load + reload
  });

  it('retry save calls the backend with the job id and reloads', async () => {
    listMock.mockResolvedValue([draft({ lifecycleState: 'preservation_failed', source: 'retry_memory', jobId: 'job-9' })]);
    await generatedDrafts.load();
    await generatedDrafts.retrySave(generatedDrafts.reviewable[0]!);
    expect(retryApiMock).toHaveBeenCalledWith('job-9');
    expect(successToast).toHaveBeenCalledWith('Draft saved to the encrypted local store');
  });

  it('discardRetry calls discardRetryGeneratedDraft with jobId, toasts, and reloads', async () => {
    const held = draft({ lifecycleState: 'preservation_failed', source: 'retry_memory', jobId: 'job-9', draftId: '' });
    listMock.mockResolvedValueOnce([held]).mockResolvedValueOnce([]);
    await generatedDrafts.load();
    const ok = await generatedDrafts.discardRetry(generatedDrafts.reviewable[0]!);
    expect(ok).toBe(true);
    expect(discardRetryApiMock).toHaveBeenCalledWith('job-9');
    expect(dismissApiMock).not.toHaveBeenCalled();
    expect(successToast).toHaveBeenCalledWith('Draft discarded');
    expect(generatedDrafts.reviewable).toHaveLength(0);
  });

  it('dismiss routes retry_memory / preservation_failed drafts to discardRetryGeneratedDraft (never empty draftId)', async () => {
    const held = draft({ lifecycleState: 'preservation_failed', source: 'retry_memory', jobId: 'job-11', draftId: '' });
    discardRetryApiMock.mockResolvedValueOnce(false);
    listMock.mockResolvedValueOnce([held]).mockResolvedValueOnce([]);
    await generatedDrafts.load();
    await generatedDrafts.dismiss(generatedDrafts.reviewable[0]!);
    expect(discardRetryApiMock).toHaveBeenCalledWith('job-11');
    expect(dismissApiMock).not.toHaveBeenCalled();
    expect(successToast).toHaveBeenCalledWith('Draft already resolved');
  });

  it('dismiss clears inspection and pendingApplyOps for persisted drafts', async () => {
    const d = draft({});
    listMock.mockResolvedValue([d]);
    await generatedDrafts.load();
    expect(generatedDrafts.inspect(generatedDrafts.reviewable[0]!)).not.toBeNull();
    applyApiMock.mockRejectedValueOnce(new Error('lost ack'));
    await generatedDrafts.apply(generatedDrafts.reviewable[0]!);
    await generatedDrafts.dismiss(generatedDrafts.reviewable[0]!);
    // After dismiss, apply must refuse without a fresh Preview (pendingApplyOps cleared).
    applyApiMock.mockClear();
    await generatedDrafts.apply(d);
    expect(applyApiMock).not.toHaveBeenCalled();
  });

  it('#11-4: sanitizes raw backend errors in logs and toasts (never leaks patient filenames)', async () => {
    const { log } = await import('../api/logging');
    listMock.mockRejectedValueOnce(new Error('DB error on Patient_John_Doe.wav'));
    await generatedDrafts.load();
    expect(JSON.stringify(vi.mocked(log.warn).mock.calls)).not.toContain('Patient_John_Doe');

    detailMock.mockRejectedValueOnce(new Error('Decrypt failed for Patient_John_Doe.wav'));
    await generatedDrafts.detail('d-1');
    expect(JSON.stringify(vi.mocked(log.warn).mock.calls)).not.toContain('Patient_John_Doe');

    dismissApiMock.mockRejectedValueOnce(new Error('Row locked for Patient_John_Doe.wav'));
    await generatedDrafts.dismiss(draft({}));
    expect(errorToast).toHaveBeenCalledWith('Dismiss failed: unexpected error');
    expect(errorToast.mock.calls.at(-1)?.[0]).not.toContain('Patient_John_Doe');

    discardRetryApiMock.mockRejectedValueOnce(new Error('Failed for Patient_John_Doe.wav'));
    const discarded = await generatedDrafts.discardRetry(
      draft({ lifecycleState: 'preservation_failed', source: 'retry_memory', jobId: 'job-err', draftId: '' }),
    );
    expect(discarded).toBe(false);
    expect(errorToast).toHaveBeenCalledWith('Discard failed: unexpected error');
    expect(errorToast.mock.calls.at(-1)?.[0]).not.toContain('Patient_John_Doe');
  });
});

describe('generatedDrafts store — C4 identity binding, precision, replay, isolation (R4)', () => {
  it('binds an explicitly inspected adopted generation, never a fresh click-time identity', async () => {
    const d = draft({ observedTargetGeneration: '4' });
    listMock.mockResolvedValue([d]);
    await generatedDrafts.load();
    // A concurrent writer moved the backend to generation 5; a fresh read
    // would rebase over that unseen edit. The explicitly inspected adopted
    // generation ('4') — what the preview displays — must win.
    readIdentityMock.mockResolvedValue({ incarnation: 'inc-1', generations: { soap_note: '5' } });
    applyApiMock.mockResolvedValue({ status: 'applied', operationId: 'op', resultGeneration: '5' });
    expect(generatedDrafts.inspect(generatedDrafts.reviewable[0]!)).not.toBeNull();
    await generatedDrafts.apply(generatedDrafts.reviewable[0]!);
    const req = applyApiMock.mock.calls[0]?.[0] as Record<string, unknown>;
    expect(req.expectedGeneration).toBe('4');
  });

  it('keeps canonical decimal generations as strings without Number rounding', async () => {
    const d = draft({});
    (d as { observedTargetGeneration?: string }).observedTargetGeneration = undefined;
    listMock.mockResolvedValue([d]);
    await generatedDrafts.load();
    (editorFrontier as any).identity = () => ({
      incarnation: 'inc-1', generations: { soap_note: '9007199254740993' },
    });
    applyApiMock.mockResolvedValue({ status: 'error', message: 'probe' } as never);
    expect(generatedDrafts.inspect(generatedDrafts.reviewable[0]!)).not.toBeNull();
    await generatedDrafts.apply(generatedDrafts.reviewable[0]!);
    expect(applyApiMock.mock.calls[0]?.[0]?.expectedGeneration).toBe('9007199254740993');
  });

  it('reuses the same operation id when an apply retries after a lost ACK', async () => {
    const d = draft({});
    listMock.mockResolvedValue([d]);
    await generatedDrafts.load();
    applyApiMock.mockRejectedValueOnce(new Error('committed but response lost'));
    applyApiMock.mockResolvedValueOnce({ status: 'replayed', operationId: 'op', resultGeneration: '5' } as never);
    expect(generatedDrafts.inspect(generatedDrafts.reviewable[0]!)).not.toBeNull();
    await generatedDrafts.apply(generatedDrafts.reviewable[0]!);
    expect(generatedDrafts.inspect(generatedDrafts.reviewable[0]!)).not.toBeNull();
    await generatedDrafts.apply(generatedDrafts.reviewable[0]!);
    const first = applyApiMock.mock.calls[0]?.[0] as Record<string, unknown>;
    const second = applyApiMock.mock.calls[1]?.[0] as Record<string, unknown>;
    expect(second.operationId).toBe(first.operationId);
  });

  it('clears the previous recording drafts immediately on selection change', async () => {
    selected.id = 'rec-1';
    listMock.mockResolvedValueOnce([draft({ recordingId: 'rec-1' })]);
    await generatedDrafts.load();
    expect(generatedDrafts.reviewable).toHaveLength(1);

    selected.id = 'rec-2';
    let resolve!: (v: unknown[]) => void;
    listMock.mockImplementationOnce(() => new Promise((r) => (resolve = r)));
    const pending = generatedDrafts.load();
    const leaked = generatedDrafts.reviewable.filter((x) => x.recordingId !== 'rec-2').length;
    resolve([]);
    await pending;
    selected.id = 'rec-1';
    expect(leaked).toBe(0);
    expect(generatedDrafts.reviewable).toHaveLength(0);
  });

  it('an older same-record response cannot resurrect a resolved draft', async () => {
    selected.id = 'rec-1';
    let oldResolve!: (v: unknown[]) => void;
    let newResolve!: (v: unknown[]) => void;
    listMock.mockImplementationOnce(() => new Promise((r) => (oldResolve = r)));
    listMock.mockImplementationOnce(() => new Promise((r) => (newResolve = r)));
    const old = generatedDrafts.load();
    const fresh = generatedDrafts.load();
    newResolve([]);
    await fresh;
    oldResolve([draft({})]);
    await old;
    expect(generatedDrafts.reviewable).toHaveLength(0);
  });
});

describe('generatedDrafts store — R5 Apply binds the DISPLAYED (adopted) identity', () => {
  it('sends the adopted generation, never the draft observed generation (unseen-edit rebase)', async () => {
    // The mounted editor/preview text was delivered under adopted identity
    // generation 3; the draft row recorded observed generation 4 (another
    // writer's edit, never displayed here). Apply must send 3 or refuse —
    // sending 4 rebases over an edit the clinician never saw.
    (editorFrontier as any).identity = () => ({ incarnation: 'inc-1', generations: { soap_note: '3' } });
    readIdentityMock.mockResolvedValue({ incarnation: 'inc-1', generations: { soap_note: '4' } });
    applyApiMock.mockResolvedValue({ status: 'applied', operationId: 'op', resultGeneration: '5' });
    const d = draft({ observedTargetGeneration: '4' });
    listMock.mockResolvedValue([d]);
    await generatedDrafts.load();
    expect(generatedDrafts.inspect(generatedDrafts.reviewable[0]!)).not.toBeNull();
    await generatedDrafts.apply(generatedDrafts.reviewable[0]!);
    const req = applyApiMock.mock.calls[0]?.[0] as Record<string, unknown>;
    expect(req.expectedGeneration).toBe('3');
  });

  it('after re-review advances the target, Apply sends the current reviewed identity', async () => {
    // Draft observed gen 4; the clinician then saved, so adopted identity 5
    // is the text now displayed. After a conflict + explicit re-review, the
    // retry must target 5 — resending 4 conflicts forever.
    (editorFrontier as any).identity = () => ({ incarnation: 'inc-1', generations: { soap_note: '5' } });
    readIdentityMock.mockResolvedValue({ incarnation: 'inc-1', generations: { soap_note: '5' } });
    applyApiMock.mockResolvedValue({ status: 'conflict', message: 'stale', currentGeneration: '5' });
    const d = draft({ observedTargetGeneration: '4' });
    listMock.mockResolvedValue([d]);
    await generatedDrafts.load();
    expect(generatedDrafts.inspect(generatedDrafts.reviewable[0]!)).not.toBeNull();
    await generatedDrafts.apply(generatedDrafts.reviewable[0]!);
    expect(generatedDrafts.inspect(generatedDrafts.reviewable[0]!)).not.toBeNull();
    await generatedDrafts.apply(generatedDrafts.reviewable[0]!);
    const sent = applyApiMock.mock.calls.map((c) => (c[0] as Record<string, unknown>).expectedGeneration);
    expect(sent[1]).toBe('5');
  });

  it('#27.8: apply() never hijacks selection back to Patient A if user switched to Patient B mid-apply', async () => {
    for (const status of ['applied', 'conflict'] as const) {
      vi.clearAllMocks();
      selected.id = 'rec-A';
      (editorFrontier as any).identity = () => ({ incarnation: 'inc-1', generations: { soap_note: '4' } });
      generatedDrafts.resetForTests();

      const d = draft({ recordingId: 'rec-A', draftId: `d-${status}` });
      listMock.mockResolvedValueOnce([d]);
      await generatedDrafts.load();
      expect(generatedDrafts.inspect(generatedDrafts.reviewable[0]!)).not.toBeNull();

      let resolveApply!: (v: unknown) => void;
      applyApiMock.mockImplementationOnce(() => new Promise((r) => { resolveApply = r; }));

      const applyPromise = generatedDrafts.apply(generatedDrafts.reviewable[0]!);
      // User switches to Patient B before apply resolves.
      selected.id = 'rec-B';
      resolveApply(
        status === 'applied'
          ? { status: 'applied', operationId: 'op', resultGeneration: '5' }
          : { status: 'conflict', message: 'stale', currentGeneration: '5' },
      );
      await applyPromise;

      expect(selectRecordingMock).not.toHaveBeenCalled();
      // Only the initial load() before apply ran — no post-apply load() hijacking B.
      expect(listMock).toHaveBeenCalledTimes(1);
    }
  });

  it('#27.8: apply() sequences selectRecording before load() when still on the same recording', async () => {
    const order: string[] = [];
    const d = draft({ recordingId: 'rec-1' });
    listMock.mockResolvedValueOnce([d]);
    await generatedDrafts.load();
    expect(generatedDrafts.inspect(generatedDrafts.reviewable[0]!)).not.toBeNull();

    let resolveSelect!: () => void;
    selectRecordingMock.mockImplementationOnce(
      () => new Promise<void>((r) => {
        order.push('select-start');
        resolveSelect = () => {
          order.push('select-end');
          r();
        };
      }),
    );
    listMock.mockImplementationOnce(async () => {
      order.push('load-start');
      return [];
    });

    const applyPromise = generatedDrafts.apply(generatedDrafts.reviewable[0]!);
    await vi.waitFor(() => expect(order).toEqual(['select-start']));
    // load() must NOT have started while selectRecording() is still in flight.
    expect(listMock).toHaveBeenCalledTimes(1);
    resolveSelect();
    await applyPromise;

    expect(order).toEqual(['select-start', 'select-end', 'load-start']);
  });

  it('M6: evictRecordings clears state, cached PHI inspections, and pending apply ops for evicted recording IDs', async () => {
    const d = draft({ draftId: 'draft-evict', recordingId: 'rec-1' });
    listMock.mockResolvedValueOnce([d]);
    await generatedDrafts.load();
    expect(generatedDrafts.reviewable).toHaveLength(1);
    const inspected = generatedDrafts.inspect(generatedDrafts.reviewable[0]!);
    expect(inspected).not.toBeNull();

    // Evicting an unrelated recording leaves rec-1 untouched.
    generatedDrafts.evictRecordings(['rec-other']);
    expect(generatedDrafts.reviewable).toHaveLength(1);

    // Evicting rec-1 clears state and invalidates cached inspection so apply() refuses without re-preview.
    generatedDrafts.evictRecordings(['rec-1']);
    expect(generatedDrafts.state.drafts).toEqual([]);
    expect(generatedDrafts.state.recordingId).toBeNull();
    errorToast.mockClear();
    const res = await generatedDrafts.apply(d);
    expect(res).toBeNull();
    expect(applyApiMock).not.toHaveBeenCalled();
    expect(errorToast).toHaveBeenCalledWith('Preview the current clinician text before Apply Draft.');
  });
});
