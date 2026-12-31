// @vitest-environment jsdom
import { render, screen, cleanup, waitFor } from '@testing-library/svelte';
import { describe, it, expect, beforeAll, beforeEach, afterEach, vi } from 'vitest';
import type { UnlistenFn } from '@tauri-apps/api/event';

let pipelineProgressHandler:
  | ((event: { payload: { recording_id: string; stage: string; error?: string } }) => void)
  | null = null;
let transcriptionStageHandler:
  | ((event: { payload: { recordingId: string; stage: string } }) => void)
  | null = null;

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(async (eventName: string, handler: unknown) => {
    if (eventName === 'pipeline-progress') {
      pipelineProgressHandler = handler as NonNullable<typeof pipelineProgressHandler>;
    } else if (eventName === 'transcription-stage') {
      transcriptionStageHandler = handler as NonNullable<typeof transcriptionStageHandler>;
    }
    const unlisten: UnlistenFn = vi.fn();
    return unlisten;
  }),
}));

vi.mock('../../api/pipeline', () => ({
  processRecording: vi.fn(async () => ({})),
  cancelPipeline: vi.fn(async () => true),
}));

vi.mock('../../api/logging', () => ({
  log: {
    info: vi.fn(),
    error: vi.fn(),
    debug: vi.fn(),
    warn: vi.fn(),
  },
}));

vi.mock('../../stores/recordings.svelte', () => ({
  recordings: {
    selectedRecording: null,
    load: vi.fn(async () => {}),
  },
  selectRecording: vi.fn(async () => {}),
}));

vi.mock('../../stores/icd9.svelte', () => ({
  icd9: {
    codeSet: null,
    descriptions: null,
    validationCache: new Map(),
    ensureValidated: vi.fn(async () => {}),
  },
}));

vi.mock('../../stores/settings.svelte', () => ({
  settings: {
    state: {
      icd_version: 'icd9',
      soap_notification_sound: false,
    },
  },
}));

import PipelineStatus from './PipelineStatus.svelte';
import { pipeline } from '../../stores/pipeline.svelte';
import { generation } from '../../stores/generation.svelte';

function makeProps() {
  return {
    soapNoteText: null,
    metadata: null,
    tokensPerSecond: null,
    regenerating: false,
    onCancel: vi.fn(),
    onRetry: vi.fn(),
    onRetrySave: vi.fn(),
    onCopySoap: vi.fn(),
    onSpeedRead: vi.fn(),
    onRegenerate: vi.fn(),
  };
}

describe('PipelineStatus.svelte live generation progress', () => {
  beforeAll(async () => {
    await pipeline.init();
    if (!pipelineProgressHandler) {
      throw new Error('pipeline-progress handler was not captured');
    }
  });

  beforeEach(() => {
    pipeline.reset();
    generation.finish();
  });

  afterEach(cleanup);

  it('renders busy transcription and SOAP waiting messages, then replaces them with live progress', async () => {
    pipeline.launch('rec-waiting');
    render(PipelineStatus, { props: makeProps() });
    transcriptionStageHandler!({ payload: { recordingId: 'rec-waiting', stage: 'waiting' } });
    await screen.findByText('Waiting for transcription server (busy)…');
    transcriptionStageHandler!({ payload: { recordingId: 'rec-waiting', stage: 'transcribing' } });
    await screen.findByText('Transcribing audio...');
    expect(screen.queryByText('Waiting for transcription server (busy)…')).toBeNull();

    pipelineProgressHandler!({ payload: { recording_id: 'rec-waiting', stage: 'generating_soap' } });
    pipeline.setStatusText('rec-waiting', 'Waiting — AI server busy (retry 1)');
    await screen.findByText('Waiting — AI server busy (retry 1)');
    expect(screen.getByRole('button', { name: 'Cancel' })).toBeTruthy();
    pipeline.setStatusText('rec-waiting', '');
    await screen.findByText('Generating SOAP note...');
    pipeline.setStatusText('rec-waiting', 'Waiting for AI server…');
    await screen.findByText('Waiting for AI server…');
    pipeline.setProgressStats('rec-waiting', { tokens: 40, elapsed_ms: 1000, tokens_per_second: 40 });
    await screen.findByText('Generating… 40 tokens · 40.0 tok/s');
    expect(screen.queryByText('Waiting for AI server…')).toBeNull();
  });

  it('renders live streaming token/sec stats from pipeline.state.current.progress during generating_soap', async () => {
    pipeline.launch('rec-1');
    render(PipelineStatus, { props: makeProps() });

    expect(screen.getByText('Transcribing audio...')).toBeTruthy();
    expect(document.querySelector('.pipeline-progress')).toBeNull();

    // Transition to generating_soap: no stats yet -> progress line stays hidden.
    pipelineProgressHandler!({
      payload: { recording_id: 'rec-1', stage: 'generating_soap' },
    });
    await screen.findByText('Generating SOAP note...');
    expect(document.querySelector('.pipeline-progress')).toBeNull();

    // Live stats arrive on the pipeline store (while generation.state.progress stays null).
    expect(generation.state.progress).toBeNull();
    pipeline.setProgressStats('rec-1', {
      tokens: 128,
      elapsed_ms: 4000,
      tokens_per_second: 32.0,
    });

    await waitFor(() => {
      const el = document.querySelector('.pipeline-progress');
      expect(el?.textContent).toBe('Generating… 128 tokens · 32.0 tok/s');
    });

    // Subsequent ticks update live in place.
    pipeline.setProgressStats('rec-1', {
      tokens: 310,
      elapsed_ms: 7500,
      tokens_per_second: 41.3,
    });
    await waitFor(() => {
      const el = document.querySelector('.pipeline-progress');
      expect(el?.textContent).toBe('Generating… 310 tokens · 41.3 tok/s');
    });

    // Completion clears and hides the live progress line.
    pipelineProgressHandler!({
      payload: { recording_id: 'rec-1', stage: 'completed' },
    });
    await screen.findByText('SOAP note ready');
    expect(document.querySelector('.pipeline-progress')).toBeNull();
  });

  it('does not leak standalone generation.state.progress into PipelineStatus', async () => {
    pipeline.launch('rec-pipeline');
    pipelineProgressHandler!({
      payload: { recording_id: 'rec-pipeline', stage: 'generating_soap' },
    });
    // Standalone GenerateTab generation running for another recording.
    generation.startGenerating('referral', 'rec-other');
    generation.setProgressStats({
      tokens: 999,
      elapsed_ms: 2000,
      tokens_per_second: 88.8,
    });

    render(PipelineStatus, { props: makeProps() });
    await screen.findByText('Generating SOAP note...');
    expect(document.querySelector('.pipeline-progress')).toBeNull();
  });

  it('#86.9: does not tear down or recreate the 1s elapsed setInterval on 500ms progress ticks', async () => {
    const setIntervalSpy = vi.spyOn(globalThis, 'setInterval');
    const clearIntervalSpy = vi.spyOn(globalThis, 'clearInterval');
    const oneSecIntervals = () => setIntervalSpy.mock.calls.filter(([, delay]) => delay === 1000);
    try {
      pipeline.launch('rec-timer');
      render(PipelineStatus, { props: makeProps() });

      pipelineProgressHandler!({
        payload: { recording_id: 'rec-timer', stage: 'generating_soap' },
      });
      await screen.findByText('Generating SOAP note...');

      expect(oneSecIntervals()).toHaveLength(1);
      const timerHandle = setIntervalSpy.mock.results[
        setIntervalSpy.mock.calls.findIndex(([, delay]) => delay === 1000)
      ]?.value;

      // Push 5 progress ticks (each replaces pipeline.state.current with a new object).
      for (let i = 1; i <= 5; i++) {
        pipeline.setProgressStats('rec-timer', {
          tokens: i * 50,
          elapsed_ms: i * 500,
          tokens_per_second: 100.0,
        });
        await waitFor(() => {
          expect(document.querySelector('.pipeline-progress')?.textContent).toContain(`${i * 50} tokens`);
        });
      }

      // The 1s elapsed interval must NOT have been torn down or recreated across progress ticks.
      expect(oneSecIntervals()).toHaveLength(1);
      expect(clearIntervalSpy).not.toHaveBeenCalledWith(timerHandle);

      // Completing the pipeline stops the 1s interval once.
      pipelineProgressHandler!({
        payload: { recording_id: 'rec-timer', stage: 'completed' },
      });
      await screen.findByText('SOAP note ready');
      expect(clearIntervalSpy).toHaveBeenCalledWith(timerHandle);
    } finally {
      setIntervalSpy.mockRestore();
      clearIntervalSpy.mockRestore();
    }
  });

  it('renders "Processing cancelled", stops the elapsed timer, hides Cancel/error text, and offers Retry on cancelled stage', async () => {
    const setIntervalSpy = vi.spyOn(globalThis, 'setInterval');
    const clearIntervalSpy = vi.spyOn(globalThis, 'clearInterval');
    try {
      const props = makeProps();
      pipeline.launch('rec-cancelled-ui');
      render(PipelineStatus, { props });

      pipelineProgressHandler!({
        payload: { recording_id: 'rec-cancelled-ui', stage: 'generating_soap' },
      });
      await screen.findByText('Generating SOAP note...');

      const timerHandle = setIntervalSpy.mock.results[
        setIntervalSpy.mock.calls.findIndex(([, delay]) => delay === 1000)
      ]?.value;

      pipelineProgressHandler!({
        payload: { recording_id: 'rec-cancelled-ui', stage: 'cancelled' },
      });

      await screen.findByText('Processing cancelled');
      expect(clearIntervalSpy).toHaveBeenCalledWith(timerHandle);
      expect(document.querySelector('.pipeline-elapsed')?.textContent).toContain('Stopped after');
      expect(document.querySelector('.pipeline-progress')).toBeNull();
      expect(document.querySelector('.error-text')).toBeNull();
      expect(screen.queryByRole('button', { name: 'Cancel' })).toBeNull();
      expect(screen.getByRole('button', { name: 'Retry' })).toBeTruthy();
    } finally {
      setIntervalSpy.mockRestore();
      clearIntervalSpy.mockRestore();
    }
  });

  it('#11-15: renders granular transcription-stage labels and falls back safely for unknown stages', async () => {
    pipeline.launch('rec-stages');
    render(PipelineStatus, { props: makeProps() });

    expect(screen.getByText('Transcribing audio...')).toBeTruthy();

    transcriptionStageHandler!({ payload: { recordingId: 'rec-stages', stage: 'loading' } });
    await screen.findByText('Loading speech model...');

    transcriptionStageHandler!({ payload: { recordingId: 'rec-stages', stage: 'diarizing' } });
    await screen.findByText('Identifying speakers...');

    transcriptionStageHandler!({ payload: { recordingId: 'rec-stages', stage: 'refining' } });
    await screen.findByText('Refining speaker turns...');

    // Unknown/unrecognized stage gracefully falls back instead of rendering raw strings.
    transcriptionStageHandler!({ payload: { recordingId: 'rec-stages', stage: 'future_stage' } });
    await screen.findByText('Transcribing audio...');
  });

  it('#11-15: shows live regenerateProgress and a Cancel button during RecordTab SOAP Regenerate', async () => {
    const onCancelRegenerate = vi.fn();
    pipeline.launch('rec-regen');
    pipelineProgressHandler!({
      payload: { recording_id: 'rec-regen', stage: 'completed' },
    });

    render(PipelineStatus, {
      props: {
        ...makeProps(),
        regenerating: true,
        regenerateProgress: { tokens: 64, elapsed_ms: 2000, tokens_per_second: 32.0 },
        regenerateCancelling: false,
        onCancelRegenerate,
      },
    });

    await waitFor(() => {
      expect(document.querySelector('.pipeline-progress')?.textContent).toBe(
        'Generating… 64 tokens · 32.0 tok/s',
      );
    });
    const cancelBtn = screen.getByRole('button', { name: 'Cancel SOAP regeneration' });
    cancelBtn.click();
    expect(onCancelRegenerate).toHaveBeenCalledTimes(1);
  });
});
