import { describe, it, expect, beforeAll, beforeEach, vi } from 'vitest';
import type { UnlistenFn } from '@tauri-apps/api/event';

let capturedHandler:
  | ((event: { payload: { recording_id: string; stage: string; error?: string } }) => void)
  | null = null;

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(async (eventName: string, handler: any) => {
    if (eventName === 'pipeline-progress') {
      capturedHandler = handler;
    }
    const unlisten: UnlistenFn = () => {};
    return unlisten;
  }),
}));

vi.mock('../api/pipeline', () => ({
  processRecording: vi.fn(async () => {}),
  cancelPipeline: vi.fn(async () => true),
}));

const logInfo = vi.fn();
const logError = vi.fn();
vi.mock('../api/logging', () => ({
  log: {
    info: (...args: unknown[]) => logInfo(...args),
    error: (...args: unknown[]) => logError(...args),
    debug: vi.fn(),
    warn: vi.fn(),
  },
}));

const selectRecordingMock = vi.fn(async (_id: string) => {});
const recordingsLoadMock = vi.fn(async () => {});
vi.mock('./recordings.svelte', () => ({
  recordings: {
    list: [],
    loading: false,
    searchQuery: '',
    selectedRecording: null,
    load: (...args: unknown[]) => recordingsLoadMock(...(args as [])),
    search: vi.fn(),
    remove: vi.fn(),
    removeAll: vi.fn(),
  },
  selectRecording: (id: string) => selectRecordingMock(id),
}));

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
    logInfo.mockReset();
    logError.mockReset();
    pipeline.reset();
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

  it('logs and swallows selectRecording rejection', async () => {
    selectRecordingMock.mockRejectedValueOnce(new Error('db down'));
    pipeline.launch('rec-1');
    handler({ payload: { recording_id: 'rec-1', stage: 'completed' } });
    await vi.waitFor(() =>
      expect(logError).toHaveBeenCalledWith(
        'Auto-select after pipeline completion failed',
        expect.objectContaining({
          recording_id: 'rec-1',
          error: expect.stringContaining('db down'),
        }),
      ),
    );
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
    logInfo.mockReset();
    logError.mockReset();
    pipeline.reset();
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
