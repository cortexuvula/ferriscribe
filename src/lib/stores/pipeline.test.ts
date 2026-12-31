import { describe, it, expect, beforeAll, beforeEach, afterEach, vi } from 'vitest';
import type { UnlistenFn } from '@tauri-apps/api/event';

let capturedHandler:
  | ((event: { payload: { recording_id: string; stage: string; error?: string } }) => void)
  | null = null;
let capturedTranscriptionStageHandler:
  | ((event: { payload: { recordingId: string; stage: string } }) => void)
  | null = null;
const {
  unlistenSpies,
  processRecordingMock,
  logInfo,
  logError,
  selectRecordingMock,
  recordingsLoadMock,
  recordingsState,
} = vi.hoisted(() => ({
  unlistenSpies: [] as ReturnType<typeof vi.fn>[],
  processRecordingMock: vi.fn(async () => ({})),
  logInfo: vi.fn(),
  logError: vi.fn(),
  selectRecordingMock: vi.fn(async (_id: string) => {}),
  recordingsLoadMock: vi.fn(async () => {}),
  recordingsState: {
    list: [],
    loading: false,
    searchQuery: '',
    selectedRecording: null as { id: string } | null,
    load: (...args: unknown[]) => recordingsLoadMock(...(args as [])),
    search: vi.fn(),
    remove: vi.fn(),
    removeAll: vi.fn(),
  },
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(async (eventName: string, handler: any) => {
    if (eventName === 'pipeline-progress') {
      capturedHandler = handler;
    } else if (eventName === 'transcription-stage') {
      capturedTranscriptionStageHandler = handler;
    }
    const unlistenSpy = vi.fn();
    unlistenSpies.push(unlistenSpy);
    const unlisten: UnlistenFn = unlistenSpy;
    return unlisten;
  }),
}));

vi.mock('../api/pipeline', () => ({
  processRecording: (...args: unknown[]) => processRecordingMock(...(args as [])),
  cancelPipeline: vi.fn(async () => true),
}));

vi.mock('../api/logging', () => ({
  log: {
    info: (...args: unknown[]) => logInfo(...args),
    error: (...args: unknown[]) => logError(...args),
    debug: vi.fn(),
    warn: vi.fn(),
  },
}));

vi.mock('./recordings.svelte', () => ({
  recordings: recordingsState,
  selectRecording: (id: string) => selectRecordingMock(id),
}));

import { listen } from '@tauri-apps/api/event';
import { pipeline } from './pipeline.svelte';

describe('pipeline auto-select on completion', () => {
  let handler: (event: { payload: { recording_id: string; stage: string; error?: string } }) => void;

  beforeAll(async () => {
    await pipeline.init();
    if (!capturedHandler) throw new Error('pipeline-progress handler was not captured');
    handler = capturedHandler;
  });

  beforeEach(() => {
    selectRecordingMock.mockReset();
    selectRecordingMock.mockResolvedValue(undefined);
    recordingsLoadMock.mockReset();
    recordingsLoadMock.mockResolvedValue(undefined);
    processRecordingMock.mockReset();
    processRecordingMock.mockResolvedValue({});
    recordingsState.selectedRecording = null;
    logInfo.mockReset();
    logError.mockReset();
    pipeline.reset();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('auto-selects the recording when the most-recently-launched pipeline completes', () => {
    pipeline.launch('rec-1');
    handler({ payload: { recording_id: 'rec-1', stage: 'completed' } });
    expect(selectRecordingMock).toHaveBeenCalledTimes(1);
    expect(selectRecordingMock).toHaveBeenCalledWith('rec-1');
  });

  it('does not auto-select when a non-current pipeline completes', () => {
    pipeline.launch('rec-1');
    pipeline.launch('rec-2');
    handler({ payload: { recording_id: 'rec-1', stage: 'completed' } });
    expect(selectRecordingMock).not.toHaveBeenCalled();
  });

  it('does not auto-select on failure of the current pipeline', () => {
    pipeline.launch('rec-1');
    handler({ payload: { recording_id: 'rec-1', stage: 'failed', error: 'boom' } });
    expect(selectRecordingMock).not.toHaveBeenCalled();
  });

  it('does not auto-select when user switched to a different recording mid-pipeline (#12-2)', () => {
    pipeline.launch('rec-1');
    recordingsState.selectedRecording = { id: 'rec-other' };
    handler({ payload: { recording_id: 'rec-1', stage: 'completed' } });
    expect(selectRecordingMock).not.toHaveBeenCalled();
  });

  it('still refreshes selection when user is viewing the same recording (#12-2)', () => {
    pipeline.launch('rec-1');
    recordingsState.selectedRecording = { id: 'rec-1' };
    handler({ payload: { recording_id: 'rec-1', stage: 'completed' } });
    expect(selectRecordingMock).toHaveBeenCalledTimes(1);
    expect(selectRecordingMock).toHaveBeenCalledWith('rec-1');
  });

  it('#11-6: refreshes selectedRecording on completion even when current was cleared or replaced by another recording', () => {
    pipeline.launch('rec-1');
    recordingsState.selectedRecording = { id: 'rec-1' };
    // Case 1: current replaced by rec-2
    pipeline.launch('rec-2');
    handler({ payload: { recording_id: 'rec-1', stage: 'completed' } });
    expect(selectRecordingMock).toHaveBeenCalledTimes(1);
    expect(selectRecordingMock).toHaveBeenCalledWith('rec-1');

    // Case 2: current cleared while rec-2 is selected
    selectRecordingMock.mockClear();
    recordingsState.selectedRecording = { id: 'rec-2' };
    pipeline.clearCurrent();
    handler({ payload: { recording_id: 'rec-2', stage: 'completed' } });
    expect(selectRecordingMock).toHaveBeenCalledTimes(1);
    expect(selectRecordingMock).toHaveBeenCalledWith('rec-2');
  });

  it('#11-15: updates transcriptionStage from scoped transcription-stage events and clears it on stage transition', () => {
    pipeline.launch('rec-1');
    pipeline.launch('rec-2');
    expect(pipeline.state.active['rec-1'].transcriptionStage).toBeNull();

    capturedTranscriptionStageHandler!({ payload: { recordingId: 'rec-1', stage: 'diarizing' } });
    expect(pipeline.state.active['rec-1'].transcriptionStage).toBe('diarizing');
    expect(pipeline.state.active['rec-2'].transcriptionStage).toBeNull();

    // Transitioning rec-1 to generating_soap clears transcriptionStage.
    handler({ payload: { recording_id: 'rec-1', stage: 'generating_soap' } });
    expect(pipeline.state.active['rec-1'].transcriptionStage).toBeNull();

    // Late transcription-stage event outside transcribing is ignored.
    capturedTranscriptionStageHandler!({ payload: { recordingId: 'rec-1', stage: 'refining' } });
    expect(pipeline.state.active['rec-1'].transcriptionStage).toBeNull();
  });

  it('logs sanitized error and swallows selectRecording rejection (#12-4)', async () => {
    selectRecordingMock.mockRejectedValueOnce(new Error('failed reading John_Doe_2026.wav'));
    pipeline.launch('rec-1');
    handler({ payload: { recording_id: 'rec-1', stage: 'completed' } });
    await vi.waitFor(() =>
      expect(logError).toHaveBeenCalledWith(
        'Auto-select after pipeline completion failed',
        expect.objectContaining({
          recording_id: 'rec-1',
          error: 'unexpected error',
        }),
      ),
    );
    const logged = JSON.stringify(logError.mock.calls);
    expect(logged).not.toContain('John_Doe');
  });
});

describe('pipeline Stage17 non-applied outcomes (W1)', () => {
  let handler: (event: { payload: { recording_id: string; stage: string; error?: string } }) => void;

  beforeAll(async () => {
    await pipeline.init();
    if (!capturedHandler) throw new Error('pipeline-progress handler was not captured');
    handler = capturedHandler;
  });

  beforeEach(() => {
    selectRecordingMock.mockReset();
    selectRecordingMock.mockResolvedValue(undefined);
    recordingsLoadMock.mockReset();
    recordingsLoadMock.mockResolvedValue(undefined);
    processRecordingMock.mockReset();
    processRecordingMock.mockResolvedValue({});
    recordingsState.selectedRecording = null;
    logInfo.mockReset();
    logError.mockReset();
    pipeline.reset();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('draft_retained is terminal, never auto-selects, and never claims completion', () => {
    pipeline.launch('rec-1');
    handler({ payload: { recording_id: 'rec-1', stage: 'draft_retained' } });
    const entry = pipeline.state.active['rec-1'];
    expect(entry.stage).toBe('draft_retained');
    expect(entry.finishedAt).not.toBeNull();
    expect(selectRecordingMock).not.toHaveBeenCalled();
    expect(logInfo).not.toHaveBeenCalledWith('Pipeline completed', expect.anything());
  });

  it('preservation_failed is terminal, never auto-selects, and logs the truthful stop', () => {
    pipeline.launch('rec-1');
    handler({ payload: { recording_id: 'rec-1', stage: 'preservation_failed' } });
    const entry = pipeline.state.active['rec-1'];
    expect(entry.stage).toBe('preservation_failed');
    expect(entry.finishedAt).not.toBeNull();
    expect(selectRecordingMock).not.toHaveBeenCalled();
    expect(logError).toHaveBeenCalledWith(
      'Pipeline stopped: output could not be preserved',
      expect.objectContaining({ recording_id: 'rec-1' }),
    );
  });

  it('draft_retained logs the retained-draft stop line', () => {
    pipeline.launch('rec-1');
    handler({ payload: { recording_id: 'rec-1', stage: 'draft_retained' } });
    expect(logInfo).toHaveBeenCalledWith(
      'Pipeline stopped: output kept as a conflict draft',
      expect.objectContaining({ recording_id: 'rec-1' }),
    );
  });

  it('a completed pipeline still auto-selects (control)', () => {
    pipeline.launch('rec-1');
    handler({ payload: { recording_id: 'rec-1', stage: 'completed' } });
    expect(selectRecordingMock).toHaveBeenCalledWith('rec-1');
  });
});

describe('pipeline duplicate-launch guard, PHI logging, cleanup & listener lifecycle', () => {
  beforeEach(async () => {
    selectRecordingMock.mockReset();
    selectRecordingMock.mockResolvedValue(undefined);
    recordingsLoadMock.mockReset();
    recordingsLoadMock.mockResolvedValue(undefined);
    processRecordingMock.mockReset();
    processRecordingMock.mockResolvedValue({});
    recordingsState.selectedRecording = null;
    logInfo.mockReset();
    logError.mockReset();
    pipeline.reset();
    await pipeline.init();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('ignores duplicate launch for an already in-flight recording without clobbering active state (#12-3)', () => {
    expect(pipeline.launch('rec-1')).toBe(true);
    expect(processRecordingMock).toHaveBeenCalledTimes(1);
    const firstEntry = pipeline.state.active['rec-1'];

    // Second launch while transcribing must be a no-op so Cancel stays intact.
    expect(pipeline.launch('rec-1')).toBe(false);
    expect(processRecordingMock).toHaveBeenCalledTimes(1);
    expect(pipeline.state.active['rec-1']).toBe(firstEntry);
    expect(pipeline.state.current?.stage).toBe('transcribing');
  });

  it('monotonic runId fences stale rejection even when retry happens in the same millisecond (#12-3)', async () => {
    const nowSpy = vi.spyOn(Date, 'now').mockReturnValue(1_700_000_000_000);
    try {
      let rejectRun1!: (e: Error) => void;
      processRecordingMock.mockImplementationOnce(
        () => new Promise((_res, rej) => { rejectRun1 = rej; }),
      );
      expect(pipeline.launch('rec-1')).toBe(true);
      // Backend marks Run 1 failed via event; user immediately clicks Retry in the same ms.
      capturedHandler!({ payload: { recording_id: 'rec-1', stage: 'failed', error: 'err1' } });
      expect(pipeline.retry('rec-1')).toBe(true);
      expect(pipeline.state.active['rec-1'].stage).toBe('transcribing');

      // Stale Run 1 promise now rejects; Run 2 must stay transcribing.
      rejectRun1(new Error('stale run 1 error'));
      await Promise.resolve();
      await Promise.resolve();
      expect(pipeline.state.active['rec-1'].stage).toBe('transcribing');
    } finally {
      nowSpy.mockRestore();
    }
  });

  it('schedules 30s cleanup and sanitizes PHI in logs when processRecording rejects (#12-3, #12-4)', async () => {
    vi.useFakeTimers();
    processRecordingMock.mockRejectedValueOnce({
      kind: 'Processing',
      message: 'Failed to open Jane_Smith_consult.wav',
    });
    pipeline.launch('rec-1');
    await vi.waitFor(() => expect(pipeline.state.active['rec-1']?.stage).toBe('failed'));

    // Raw patient filename must never reach log.error.
    const logged = JSON.stringify(logError.mock.calls);
    expect(logged).not.toContain('Jane_Smith');
    expect(logError).toHaveBeenCalledWith(
      'Pipeline command failed',
      expect.objectContaining({
        recordingId: 'rec-1',
        error: 'unexpected error',
        errorKind: 'Processing',
      }),
    );

    // 30s cleanup removes the failed entry from active map.
    vi.advanceTimersByTime(30_000);
    expect(pipeline.state.active['rec-1']).toBeUndefined();
  });

  it('sanitizes raw dynamic error strings on pipeline-progress failed events (#12-4)', () => {
    pipeline.launch('rec-1');
    capturedHandler!({
      payload: {
        recording_id: 'rec-1',
        stage: 'failed',
        error: 'Could not read Patient_Secret_Name.wav',
      },
    });
    const logged = JSON.stringify(logError.mock.calls);
    expect(logged).not.toContain('Patient_Secret_Name');
    expect(logError).toHaveBeenCalledWith('Pipeline failed', {
      recording_id: 'rec-1',
      error: 'unexpected error',
    });
  });

  it('tears down prior listeners on re-init and unregisters late listeners if destroy races init (#12-15)', async () => {
    unlistenSpies.length = 0;
    await pipeline.init();
    const firstBatch = [...unlistenSpies];
    expect(firstBatch.length).toBe(4);

    // Second init must tear down the first batch.
    await pipeline.init();
    for (const spy of firstBatch) {
      expect(spy).toHaveBeenCalledTimes(1);
    }

    // Racing destroy() mid-init must immediately unlisten late resolutions.
    let resolveFirst!: (u: UnlistenFn) => void;
    const lateUnlisten = vi.fn();
    vi.mocked(listen).mockImplementationOnce(
      () => new Promise<UnlistenFn>((resolve) => { resolveFirst = resolve; }),
    );
    const pendingInit = pipeline.init();
    pipeline.destroy();
    resolveFirst(lateUnlisten);
    await pendingInit;
    expect(lateUnlisten).toHaveBeenCalledTimes(1);

    // Restore listeners for any subsequent tests.
    await pipeline.init();
  });
});

describe('pipeline live generation progress stats', () => {
  beforeEach(async () => {
    selectRecordingMock.mockReset();
    selectRecordingMock.mockResolvedValue(undefined);
    recordingsLoadMock.mockReset();
    recordingsLoadMock.mockResolvedValue(undefined);
    processRecordingMock.mockReset();
    processRecordingMock.mockResolvedValue({});
    recordingsState.selectedRecording = null;
    logInfo.mockReset();
    logError.mockReset();
    pipeline.reset();
    await pipeline.init();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  const sampleStats = { tokens: 128, elapsed_ms: 4000, tokens_per_second: 32.0 };
  const updatedStats = { tokens: 256, elapsed_ms: 6000, tokens_per_second: 42.7 };

  it('scopes waiting text to SOAP pipelines and clears it when stats arrive', () => {
    pipeline.launch('rec-1');
    pipeline.setStatusText('rec-1', 'Waiting for local AI server…');
    expect(pipeline.state.current?.statusText).toBeFalsy();
    pipeline.setStatusText('missing', 'Waiting for local AI server…');
    expect(pipeline.state.active.missing).toBeUndefined();

    capturedHandler!({ payload: { recording_id: 'rec-1', stage: 'generating_soap' } });
    pipeline.setStatusText('rec-1', 'Waiting for local AI server…');
    expect(pipeline.state.current?.statusText).toBe('Waiting for local AI server…');
    pipeline.setProgressStats('rec-1', null);
    expect(pipeline.state.current?.statusText).toBe('Waiting for local AI server…');
    pipeline.setProgressStats('rec-1', sampleStats);
    expect(pipeline.state.current?.statusText).toBeNull();
    expect(pipeline.state.active['rec-1'].statusText).toBeNull();

    pipeline.launch('rec-2');
    pipeline.setStatusText('rec-1', 'Waiting again…');
    expect(pipeline.state.active['rec-1'].statusText).toBe('Waiting again…');
    expect(pipeline.state.current?.recordingId).toBe('rec-2');
    expect(pipeline.state.current?.statusText).toBeFalsy();
    pipeline.setStatusText('rec-1', null);
    expect(pipeline.state.active['rec-1'].statusText).toBeNull();
  });

  it.each(['transcribing', 'completed', 'cancelled', 'failed', 'draft_retained', 'preservation_failed'])(
    'clears waiting text on transition to %s and ignores late waiting events',
    (stage) => {
      pipeline.launch('rec-1');
      capturedHandler!({ payload: { recording_id: 'rec-1', stage: 'generating_soap' } });
      pipeline.setStatusText('rec-1', 'Waiting for local AI server…');
      capturedHandler!({ payload: { recording_id: 'rec-1', stage } });
      expect(pipeline.state.current?.statusText).toBeNull();
      pipeline.setStatusText('rec-1', 'Stale wait');
      expect(pipeline.state.active['rec-1'].statusText).toBeNull();
    },
  );

  it('tracks live progress for an active recording in generating_soap and ignores unrelated recordings', () => {
    pipeline.launch('rec-1');
    expect(pipeline.state.current?.progress).toBeNull();
    expect(pipeline.state.active['rec-1'].progress).toBeNull();

    // Ignored while still transcribing (not yet in generating_soap).
    pipeline.setProgressStats('rec-1', sampleStats);
    expect(pipeline.state.current?.progress).toBeNull();

    // Enter generating_soap -> progress stats update both active and current.
    capturedHandler!({ payload: { recording_id: 'rec-1', stage: 'generating_soap' } });
    pipeline.setProgressStats('rec-1', sampleStats);
    expect(pipeline.state.active['rec-1'].progress).toEqual(sampleStats);
    expect(pipeline.state.current?.progress).toEqual(sampleStats);

    // Subsequent streaming ticks overwrite with latest stats.
    pipeline.setProgressStats('rec-1', updatedStats);
    expect(pipeline.state.current?.progress).toEqual(updatedStats);

    // Unrelated recording events are ignored and do not create phantom entries.
    pipeline.setProgressStats('rec-unrelated', sampleStats);
    expect(pipeline.state.active['rec-unrelated']).toBeUndefined();
    expect(pipeline.state.current?.progress).toEqual(updatedStats);

    // Explicit null clears live stats while remaining in generating_soap.
    pipeline.setProgressStats('rec-1', null);
    expect(pipeline.state.active['rec-1'].progress).toBeNull();
    expect(pipeline.state.current?.progress).toBeNull();
  });

  it('updates a background pipeline entry without mutating a different current pipeline', () => {
    pipeline.launch('rec-1');
    capturedHandler!({ payload: { recording_id: 'rec-1', stage: 'generating_soap' } });
    pipeline.launch('rec-2');
    capturedHandler!({ payload: { recording_id: 'rec-2', stage: 'generating_soap' } });

    pipeline.setProgressStats('rec-1', sampleStats);
    expect(pipeline.state.active['rec-1'].progress).toEqual(sampleStats);
    expect(pipeline.state.current?.recordingId).toBe('rec-2');
    expect(pipeline.state.current?.progress).toBeNull();
  });

  it.each(['completed', 'cancelled', 'failed', 'draft_retained', 'preservation_failed'] as const)(
    'clears progress when transitioning to terminal stage %s and ignores late stats',
    (terminalStage) => {
      pipeline.launch('rec-1');
      capturedHandler!({ payload: { recording_id: 'rec-1', stage: 'generating_soap' } });
      pipeline.setProgressStats('rec-1', sampleStats);
      expect(pipeline.state.current?.progress).toEqual(sampleStats);

      capturedHandler!({
        payload: {
          recording_id: 'rec-1',
          stage: terminalStage,
          ...(terminalStage === 'failed' ? { error: 'boom' } : {}),
        },
      });
      expect(pipeline.state.active['rec-1'].progress).toBeNull();
      expect(pipeline.state.current?.progress).toBeNull();

      // Late streaming events after terminal transition must not repopulate progress.
      pipeline.setProgressStats('rec-1', updatedStats);
      expect(pipeline.state.active['rec-1'].progress).toBeNull();
      expect(pipeline.state.current?.progress).toBeNull();
    },
  );

  it('clears progress when processRecording command rejects', async () => {
    let rejectRun!: (err: Error) => void;
    processRecordingMock.mockImplementationOnce(
      () => new Promise((_resolve, reject) => { rejectRun = reject; }),
    );
    pipeline.launch('rec-1');
    capturedHandler!({ payload: { recording_id: 'rec-1', stage: 'generating_soap' } });
    pipeline.setProgressStats('rec-1', sampleStats);
    expect(pipeline.state.current?.progress).toEqual(sampleStats);

    rejectRun(new Error('backend failure'));
    await vi.waitFor(() => expect(pipeline.state.active['rec-1']?.stage).toBe('failed'));
    expect(pipeline.state.active['rec-1'].progress).toBeNull();
    expect(pipeline.state.current?.progress).toBeNull();
  });

  it('clears progress on reset()', () => {
    pipeline.launch('rec-1');
    capturedHandler!({ payload: { recording_id: 'rec-1', stage: 'generating_soap' } });
    pipeline.setProgressStats('rec-1', sampleStats);
    expect(pipeline.state.current?.progress).toEqual(sampleStats);

    pipeline.reset();
    expect(pipeline.state.current).toBeNull();
    expect(pipeline.state.active).toEqual({});
  });

  it('treats pipeline-progress stage "cancelled" as terminal: freezes clock, clears progress, logs info, refreshes recordings, and schedules cleanup', () => {
    vi.useFakeTimers();
    pipeline.launch('rec-cancel-evt');
    capturedHandler!({ payload: { recording_id: 'rec-cancel-evt', stage: 'generating_soap' } });
    pipeline.setProgressStats('rec-cancel-evt', sampleStats);

    capturedHandler!({ payload: { recording_id: 'rec-cancel-evt', stage: 'cancelled' } });

    const entry = pipeline.state.active['rec-cancel-evt'];
    expect(entry.stage).toBe('cancelled');
    expect(entry.error).toBeNull();
    expect(entry.progress).toBeNull();
    expect(entry.finishedAt).not.toBeNull();
    expect(pipeline.state.current?.stage).toBe('cancelled');
    expect(logInfo).toHaveBeenCalledWith('Pipeline cancelled', { recording_id: 'rec-cancel-evt' });
    expect(logError).not.toHaveBeenCalled();
    expect(recordingsLoadMock).toHaveBeenCalledTimes(1);
    expect(selectRecordingMock).not.toHaveBeenCalled();

    // 30s cleanup removes the cancelled entry from active map.
    vi.advanceTimersByTime(30_000);
    expect(pipeline.state.active['rec-cancel-evt']).toBeUndefined();
  });

  it('handles AppError::Cancelled rejection cleanly without overwriting stage to failed or calling log.error', async () => {
    vi.useFakeTimers();
    let rejectRun!: (err: unknown) => void;
    processRecordingMock.mockImplementationOnce(
      () => new Promise((_resolve, reject) => { rejectRun = reject; }),
    );
    pipeline.launch('rec-cancel-rej');
    capturedHandler!({ payload: { recording_id: 'rec-cancel-rej', stage: 'generating_soap' } });
    pipeline.setProgressStats('rec-cancel-rej', sampleStats);

    rejectRun({ kind: 'Cancelled', message: 'Operation cancelled' });
    await vi.waitFor(() => expect(pipeline.state.active['rec-cancel-rej']?.stage).toBe('cancelled'));

    const entry = pipeline.state.active['rec-cancel-rej'];
    expect(entry.error).toBeNull();
    expect(entry.progress).toBeNull();
    expect(entry.finishedAt).not.toBeNull();
    expect(pipeline.state.current?.stage).toBe('cancelled');
    expect(logInfo).toHaveBeenCalledWith('Pipeline cancelled', { recordingId: 'rec-cancel-rej' });
    expect(logError).not.toHaveBeenCalled();

    vi.advanceTimersByTime(30_000);
    expect(pipeline.state.active['rec-cancel-rej']).toBeUndefined();
  });

  it('#27.6: markDraftRetained transitions preservation_failed -> draft_retained both before and after 30s active cleanup', () => {
    vi.useFakeTimers();
    pipeline.launch('rec-pf-1');
    capturedHandler!({ payload: { recording_id: 'rec-pf-1', stage: 'preservation_failed', error: 'disk full' } });
    expect(pipeline.state.current?.stage).toBe('preservation_failed');
    expect(pipeline.state.active['rec-pf-1']?.stage).toBe('preservation_failed');

    // Immediate transition updates both current and active.
    pipeline.markDraftRetained('rec-pf-1');
    expect(pipeline.state.current?.stage).toBe('draft_retained');
    expect(pipeline.state.current?.error).toBeNull();
    expect(pipeline.state.active['rec-pf-1']?.stage).toBe('draft_retained');

    // Also works after 30s cleanup removed active[id] while current remains.
    pipeline.launch('rec-pf-2');
    capturedHandler!({ payload: { recording_id: 'rec-pf-2', stage: 'preservation_failed', error: 'disk full' } });
    vi.advanceTimersByTime(30_000);
    expect(pipeline.state.active['rec-pf-2']).toBeUndefined();
    expect(pipeline.state.current?.stage).toBe('preservation_failed');

    pipeline.markDraftRetained('rec-pf-2');
    expect(pipeline.state.current?.stage).toBe('draft_retained');
    expect(pipeline.state.current?.error).toBeNull();

    // No-op on non-preservation_failed stages.
    pipeline.launch('rec-done');
    capturedHandler!({ payload: { recording_id: 'rec-done', stage: 'completed' } });
    pipeline.markDraftRetained('rec-done');
    expect(pipeline.state.current?.stage).toBe('completed');
  });
});
