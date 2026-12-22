import { describe, it, expect, beforeEach, vi } from 'vitest';

vi.mock('../api/generation', () => ({
  cancelGeneration: vi.fn(),
}));

import { cancelGeneration } from '../api/generation';
import { generation } from './generation.svelte';

const cancelGenerationMock = vi.mocked(cancelGeneration);

describe('GenerationStore', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    generation.clearError();
    generation.finish();
  });

  it('starts in idle state', () => {
    expect(generation.state.generating).toBeNull();
    expect(generation.state.generatingRecordingId).toBeNull();
    expect(generation.state.cancelling).toBe(false);
    expect(generation.state.error).toBeNull();
    expect(generation.state.errorRecordingId).toBeNull();
    expect(generation.state.progressStatus).toBeNull();
    expect(generation.state.lastFailedType).toBeNull();
  });

  it('startGenerating sets the generating type and clears error', () => {
    generation.setError('previous error', 'rec-old');
    generation.startGenerating('soap', 'rec-1');
    expect(generation.state.generating).toBe('soap');
    expect(generation.state.generatingRecordingId).toBe('rec-1');
    expect(generation.state.cancelling).toBe(false);
    expect(generation.state.error).toBeNull();
    expect(generation.state.errorRecordingId).toBeNull();
  });

  it('setError captures lastFailedType and errorRecordingId before nulling generating', () => {
    generation.startGenerating('referral', 'rec-1');
    generation.setError('something went wrong');
    expect(generation.state.generating).toBeNull();
    expect(generation.state.generatingRecordingId).toBeNull();
    expect(generation.state.cancelling).toBe(false);
    expect(generation.state.error).toBe('something went wrong');
    expect(generation.state.errorRecordingId).toBe('rec-1');
    expect(generation.state.lastFailedType).toBe('referral');
  });

  it('finish clears all state', () => {
    generation.startGenerating('letter', 'rec-1');
    generation.setProgress('step 1');
    generation.finish();
    expect(generation.state.generating).toBeNull();
    expect(generation.state.generatingRecordingId).toBeNull();
    expect(generation.state.cancelling).toBe(false);
    expect(generation.state.progressStatus).toBeNull();
    expect(generation.state.error).toBeNull();
    expect(generation.state.errorRecordingId).toBeNull();
    expect(generation.state.lastFailedType).toBeNull();
  });

  it('clearError clears error, errorRecordingId, and lastFailedType', () => {
    generation.startGenerating('soap', 'rec-1');
    generation.setError('oops');
    generation.clearError();
    expect(generation.state.error).toBeNull();
    expect(generation.state.errorRecordingId).toBeNull();
    expect(generation.state.lastFailedType).toBeNull();
  });

  it('setProgress updates progressStatus', () => {
    generation.startGenerating('soap', 'rec-1');
    generation.setProgress('transcribing…');
    expect(generation.state.progressStatus).toBe('transcribing…');
  });

  it('a new generation replaces the tracked recording id', () => {
    generation.startGenerating('soap', 'rec-1');
    generation.finish();
    generation.startGenerating('letter', 'rec-2');
    expect(generation.state.generatingRecordingId).toBe('rec-2');
  });

  it('cancel() returns false without invoking backend when idle', async () => {
    const result = await generation.cancel();
    expect(result).toBe(false);
    expect(cancelGenerationMock).not.toHaveBeenCalled();
  });

  it('cancel() invokes cancelGeneration, sets cancelling, ignores late progress, and prevents double cancel', async () => {
    let resolveCancel!: (v: boolean) => void;
    cancelGenerationMock.mockReturnValueOnce(new Promise((r) => (resolveCancel = r)));

    generation.startGenerating('soap', 'rec-1');
    generation.setProgressStats({ tokens: 42, elapsed_ms: 2000, tokens_per_second: 21 });

    const pending = generation.cancel();
    expect(generation.state.cancelling).toBe(true);
    expect(generation.state.progressStatus).toBe('Cancelling…');
    expect(generation.state.progress).toBeNull();

    // Late progress events while cancelling must not overwrite the cancelling status.
    generation.setProgress('Soap: generating');
    generation.setProgressStats({ tokens: 50, elapsed_ms: 2500, tokens_per_second: 20 });
    expect(generation.state.progressStatus).toBe('Cancelling…');
    expect(generation.state.progress).toBeNull();

    // Second cancel call while already cancelling is a no-op.
    expect(await generation.cancel()).toBe(false);
    expect(cancelGenerationMock).toHaveBeenCalledTimes(1);

    resolveCancel(true);
    expect(await pending).toBe(true);
    expect(cancelGenerationMock).toHaveBeenCalledWith('rec-1');
    expect(generation.state.error).toBeNull();
    // Stays in cancelling state until the in-flight invoke rejects and calls finish().
    expect(generation.state.cancelling).toBe(true);
    generation.finish();
    expect(generation.state.generating).toBeNull();
    expect(generation.state.cancelling).toBe(false);
  });

  it('#87.6: cancel() retries when backend returns false early and succeeds once lock is acquired', async () => {
    cancelGenerationMock.mockResolvedValueOnce(false).mockResolvedValueOnce(true);
    generation.startGenerating('referral', 'rec-2');
    const result = await generation.cancel([1, 1]);
    expect(result).toBe(true);
    expect(cancelGenerationMock).toHaveBeenCalledTimes(2);
    expect(generation.state.generating).toBe('referral');
    expect(generation.state.generatingRecordingId).toBe('rec-2');
    expect(generation.state.cancelling).toBe(true);
    expect(generation.state.error).toBeNull();
  });

  it('#87.6: cancel() does not call finish() prematurely if backend keeps returning false while run is unsettled', async () => {
    cancelGenerationMock.mockResolvedValue(false);
    generation.startGenerating('referral', 'rec-2');
    const result = await generation.cancel([1, 1]);
    expect(result).toBe(false);
    expect(cancelGenerationMock).toHaveBeenCalledTimes(3);
    // Run is still in flight — keep generating active and clear cancelling so
    // the user can retry Cancel or wait for the invoke to settle.
    expect(generation.state.generating).toBe('referral');
    expect(generation.state.generatingRecordingId).toBe('rec-2');
    expect(generation.state.cancelling).toBe(false);
    expect(generation.state.error).toBeNull();
  });

  it('#87.6: cancel() stops retrying immediately if the run settles during retry delay', async () => {
    cancelGenerationMock.mockResolvedValueOnce(false);
    const runId = generation.startGenerating('soap', 'rec-early');
    const cancelPromise = generation.cancel([20, 20]);
    // Yield so first cancelGeneration resolves, then settle the run before retry fires.
    await Promise.resolve();
    generation.finish(runId);
    const result = await cancelPromise;
    expect(result).toBe(false);
    expect(cancelGenerationMock).toHaveBeenCalledTimes(1);
    expect(generation.state.generating).toBeNull();
  });

  it('#87.6: monotonic runId prevents a superseded run from wiping a subsequent recording generation', () => {
    const run1 = generation.startGenerating('soap', 'rec-a');
    const run2 = generation.startGenerating('letter', 'rec-b');
    expect(run2).toBeGreaterThan(run1);

    // Late finish or error from run1 must be ignored.
    expect(generation.finish(run1)).toBe(false);
    expect(generation.state.generating).toBe('letter');
    expect(generation.state.generatingRecordingId).toBe('rec-b');

    expect(generation.setError('late failure from rec-a', 'rec-a', run1)).toBe(false);
    expect(generation.state.generating).toBe('letter');
    expect(generation.state.generatingRecordingId).toBe('rec-b');
    expect(generation.state.error).toBeNull();

    // Matching run2 settles cleanly.
    expect(generation.finish(run2)).toBe(true);
    expect(generation.state.generating).toBeNull();
  });

  it('cancel() resets cancelling flag if IPC throws', async () => {
    cancelGenerationMock.mockRejectedValueOnce(new Error('IPC error'));
    generation.startGenerating('soap', 'rec-3');
    await expect(generation.cancel()).rejects.toThrow('IPC error');
    expect(generation.state.cancelling).toBe(false);
    expect(generation.state.generating).toBe('soap');
  });
});
