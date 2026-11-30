// @vitest-environment jsdom
import { beforeEach, expect, it, vi } from 'vitest';
const h = vi.hoisted(() => ({
  selected: { id: 'rec-1', soap_note: 'displayed generation 3' },
  identity: { recordingId: 'rec-1', incarnation: 'inc-1', generations: { soap_note: '3' } },
  dirty: false, token: 0,
  apply: vi.fn(), error: vi.fn(), success: vi.fn(), refresh: vi.fn(),
}));
vi.mock('../api/generatedDrafts', () => ({
  listGeneratedDrafts: vi.fn(async () => []), getGeneratedDraft: vi.fn(),
  applyGeneratedDraft: (...a: unknown[]) => h.apply(...a),
  dismissGeneratedDraft: vi.fn(), retryPreserveGeneratedDraft: vi.fn(),
}));
vi.mock('./recordings.svelte', () => ({ recordings: { get selectedRecording() { return h.selected; } }, selectRecording: (...a: unknown[]) => h.refresh(...a) }));
vi.mock('./editorFrontier', () => ({ editorFrontier: {
  identity: () => h.identity,
  capture: () => ({ token: h.token }), matches: (s: { token: number }) => s.token === h.token,
  value: (_t: unknown, v: string) => v,
} }));
vi.mock('./editLedger.svelte', () => ({ editLedger: { needsAttention: () => h.dirty, savedReceipt: () => null } }));
vi.mock('./toasts.svelte', () => ({ toasts: { error: (...a: unknown[]) => h.error(...a), success: (...a: unknown[]) => h.success(...a) } }));
vi.mock('../api/logging', () => ({ log: { warn: vi.fn() } }));
import { generatedDrafts } from './generatedDrafts.svelte';
const d = { draftId: 'draft-1', jobId: 'job-1', recordingId: 'rec-1', field: 'soap_note', source: 'db', lifecycleState: 'unapplied', observedTargetGeneration: '4' } as any;
beforeEach(() => {
  vi.clearAllMocks(); generatedDrafts.resetForTests(); h.dirty = false; h.token = 0;
  h.identity = { recordingId: 'rec-1', incarnation: 'inc-1', generations: { soap_note: '3' } };
  h.apply.mockResolvedValue({ status: 'conflict', currentGeneration: '5' });
});
it('R6 refuses Apply without explicit inspection, never falling back to draft observed 4', async () => {
  await generatedDrafts.apply(d);
  expect(h.apply).not.toHaveBeenCalled();
  expect(h.error).toHaveBeenCalledWith(expect.stringContaining('Preview'));
});
it('R6 conflict invalidates inspection: adoption of 5 alone cannot authorize a second click', async () => {
  // Optional call lets this exact regression execute against the predecessor;
  // absence of the new seam does not turn its semantic failure into setup RED.
  (generatedDrafts as any).inspect?.(d);
  await generatedDrafts.apply(d);
  h.identity.generations.soap_note = '5';
  await generatedDrafts.apply(d);
  expect(h.apply).toHaveBeenCalledTimes(1);
});
it('R6 unsaved displayed text cannot borrow a durable generation for Apply', async () => {
  h.dirty = true;
  (generatedDrafts as any).inspect?.(d);
  await generatedDrafts.apply(d);
  expect(h.apply).not.toHaveBeenCalled();
});
it('R6 explicit reinspection binds displayed3 then5 with a new op while lost ACK reuses the exact tuple', async () => {
  const first = (generatedDrafts as any).inspect?.(d);
  expect(first?.text).toBe('displayed generation 3');
  await generatedDrafts.apply(d);
  expect(h.apply.mock.calls[0][0].expectedGeneration).toBe('3');
  h.identity.generations.soap_note = '5';
  (generatedDrafts as any).inspect?.(d);
  h.apply.mockRejectedValueOnce(new Error('lost ACK'));
  await generatedDrafts.apply(d);
  h.apply.mockResolvedValueOnce({ status: 'replayed' });
  await generatedDrafts.apply(d);
  expect(h.apply.mock.calls[1][0].expectedGeneration).toBe('5');
  expect(h.apply.mock.calls[1][0].operationId).not.toBe(h.apply.mock.calls[0][0].operationId);
  expect(h.apply.mock.calls[2][0]).toEqual(h.apply.mock.calls[1][0]);
});
