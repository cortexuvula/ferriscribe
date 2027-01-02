import { describe, it, expect, beforeEach, vi } from 'vitest';

// Mock the API + event modules so the store doesn't try to call Tauri.
vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn().mockResolvedValue(vi.fn()),
}));
vi.mock('../api/audio', () => ({
  startRecording: vi.fn().mockResolvedValue('rec-123'),
  stopRecording: vi.fn().mockResolvedValue({
    recording_id: 'rec-123',
    peak: 0.5,
    rms: 0.05,
    duration_secs: 10,
    signal_secs: 9,
    is_silent: false,
    stream_error: null,
    write_error: null,
  }),
  pauseRecording: vi.fn().mockResolvedValue(undefined),
  resumeRecording: vi.fn().mockResolvedValue(undefined),
  cancelRecording: vi.fn().mockResolvedValue(undefined),
  getRecordingState: vi
    .fn()
    .mockResolvedValue({ active: false, recording_id: null, paused: false }),
  listAudioDevices: vi.fn().mockResolvedValue([]),
  checkRecordingAudioLevels: vi.fn().mockResolvedValue(null),
}));
vi.mock('../api/logging', () => ({
  log: { info: vi.fn(), warn: vi.fn(), error: vi.fn() },
}));
vi.mock('../types/errors', () => ({
  formatError: vi.fn((e: unknown) => String(e)),
  isTauriError: vi.fn((e: unknown) => !!e && typeof e === 'object' && typeof (e as { kind?: unknown }).kind === 'string' && typeof (e as { message?: unknown }).message === 'string'),
}));

const { audio } = await import('./audio.svelte');

import { listen } from '@tauri-apps/api/event';
import { getRecordingState, startRecording, stopRecording, pauseRecording, resumeRecording } from '../api/audio';
import { log } from '../api/logging';

describe('AudioStore', () => {
  beforeEach(() => {
    audio.reset();
  });

  it('starts in idle state', () => {
    expect(audio.state.state).toBe('idle');
    expect(audio.state.elapsed).toBe(0);
    expect(audio.waveformData).toEqual([]);
    expect(audio.state.error).toBeNull();
  });

  it('reset returns to initial state', () => {
    audio.pushWaveform([0.1, 0.2]);
    audio.state = { ...audio.state, elapsed: 42, state: 'stopped' };
    audio.reset();
    expect(audio.state.state).toBe('idle');
    expect(audio.state.elapsed).toBe(0);
    expect(audio.waveformData).toEqual([]);
  });

  it('pushWaveform appends and caps at 256 samples without cloning audio.state (#11-17)', () => {
    const stateBefore = audio.state;
    audio.pushWaveform([0.1, 0.2, 0.3]);
    expect(audio.waveformData).toEqual([0.1, 0.2, 0.3]);
    expect(audio.state).toBe(stateBefore);
    // Push more than 256 to test the cap
    const big = Array.from({ length: 300 }, (_, i) => i / 300);
    audio.pushWaveform(big);
    expect(audio.waveformData.length).toBe(256);
    expect(audio.state).toBe(stateBefore);
  });

  it('startRecording transitions to recording state', async () => {
    await audio.startRecording('Test Device');
    expect(audio.state.state).toBe('recording');
    expect(audio.state.elapsed).toBe(0);
    expect(audio.state.deviceName).toBe('Test Device');
    expect(audio.state.lastRecordingId).toBe('rec-123');
    expect(audio.state.error).toBeNull();
  });

  it('stop transitions to stopped state', async () => {
    await audio.startRecording();
    await audio.stop();
    expect(audio.state.state).toBe('stopped');
  });

  it('stop keeps the watchdog verdict keyed by its own recording id', async () => {
    await audio.startRecording();
    const id = await audio.stop();
    expect(id).toBe('rec-123');
    expect(audio.state.lastRecordingHealth?.recording_id).toBe('rec-123');
    expect(audio.state.lastRecordingHealth?.is_silent).toBe(false);
  });

  it('startRecording clears a stale verdict from the previous recording', async () => {
    await audio.startRecording();
    await audio.stop();
    expect(audio.state.lastRecordingHealth).not.toBeNull();

    // Next recording must begin without the previous verdict — the
    // silence dialog reads it, and a stale one mis-diagnoses the new one.
    await audio.startRecording();
    expect(audio.state.lastRecordingHealth).toBeNull();
  });

  it('busy is false at rest and exposes the in-flight guard', async () => {
    expect(audio.busy).toBe(false);
    await audio.startRecording();
    expect(audio.busy).toBe(false);
    await audio.stop();
    expect(audio.busy).toBe(false);
  });

  it('pause transitions to paused state', async () => {
    await audio.startRecording();
    await audio.pause();
    expect(audio.state.state).toBe('paused');
  });

  it('resume transitions back to recording state', async () => {
    await audio.startRecording();
    await audio.pause();
    await audio.resume();
    expect(audio.state.state).toBe('recording');
  });

  it('cancel resets to initial state', async () => {
    await audio.startRecording();
    await audio.cancel();
    expect(audio.state.state).toBe('idle');
    expect(audio.state.elapsed).toBe(0);
  });

  it('destroy cleans up without errors', () => {
    audio.pushWaveform([0.5]);
    audio.destroy();
    // Should not throw; state unchanged by destroy (only internal cleanup)
    expect(audio.waveformData).toEqual([0.5]);
  });

  it('rehydrate recovers a running orphan recording', async () => {
    vi.mocked(getRecordingState).mockResolvedValueOnce({
      active: true,
      recording_id: 'rec-999',
      elapsed_secs: 65,
      paused: false,
    });
    await audio.rehydrate();
    expect(audio.state.state).toBe('recording');
    expect(audio.state.elapsed).toBe(65);
    expect(audio.state.lastRecordingId).toBe('rec-999');
    audio.destroy();
  });

  it('rehydrate keeps a paused orphan paused without ticking the timer', async () => {
    vi.mocked(getRecordingState).mockResolvedValueOnce({
      active: true,
      recording_id: 'rec-999',
      elapsed_secs: 65,
      paused: true,
    });
    await audio.rehydrate();
    expect(audio.state.state).toBe('paused');
    expect(audio.state.elapsed).toBe(65);
    // The timer must stay stopped while paused — elapsed frozen just over a
    // second later. (Before the paused flag existed, rehydrate always
    // reported 'recording' and started the timer, drifting the display from
    // the pause-aware duration the backend persists.)
    await new Promise((resolve) => setTimeout(resolve, 1100));
    expect(audio.state.elapsed).toBe(65);
    audio.destroy();
  });

  it('failed stop clears lastRecordingId/lastRecordingHealth, returns to idle, and sanitizes log (#12-4, #12-8)', async () => {
    vi.mocked(log.error).mockClear();
    await audio.startRecording();
    expect(audio.state.lastRecordingId).toBe('rec-123');

    vi.mocked(stopRecording).mockRejectedValueOnce({
      kind: 'Audio',
      message: 'Failed to finalize John_Doe_visit.wav',
    });
    const res = await audio.stop();
    expect(res).toBeNull();
    expect(audio.state.state).toBe('idle');
    expect(audio.state.lastRecordingId).toBeNull();
    expect(audio.state.lastRecordingHealth).toBeNull();
    expect(audio.state.error).toBeTruthy();

    const logged = JSON.stringify(vi.mocked(log.error).mock.calls);
    expect(logged).not.toContain('John_Doe');
    expect(log.error).toHaveBeenCalledWith(
      'Failed to stop recording',
      expect.objectContaining({ error: 'unexpected error', errorKind: 'Audio' }),
    );
  });

  it('busy blocks reset, pause, and resume while stop is resolving (#12-8)', async () => {
    vi.mocked(pauseRecording).mockClear();
    vi.mocked(resumeRecording).mockClear();
    await audio.startRecording();

    let resolveStop!: (v: Awaited<ReturnType<typeof stopRecording>>) => void;
    vi.mocked(stopRecording).mockImplementationOnce(
      () => new Promise((resolve) => { resolveStop = resolve; }),
    );

    const stopPromise = audio.stop();
    expect(audio.busy).toBe(true);

    // reset(), pause(), and resume() must all be no-ops while busy.
    audio.reset();
    await audio.pause();
    await audio.resume();
    expect(pauseRecording).not.toHaveBeenCalled();
    expect(resumeRecording).not.toHaveBeenCalled();
    expect(audio.state.state).toBe('stopped');

    resolveStop({
      recording_id: 'rec-123',
      peak: 0.4,
      rms: 0.04,
      duration_secs: 5,
      signal_secs: 4,
      is_silent: false,
      stream_error: null,
      write_error: null,
    });
    const id = await stopPromise;
    expect(id).toBe('rec-123');
    expect(audio.busy).toBe(false);
  });

  it('unregisters late capture listeners if destroy races subscribeCaptureEvents (#12-15)', async () => {
    let resolveWaveform!: (u: () => void) => void;
    const lateUnlisten = vi.fn();
    vi.mocked(listen).mockImplementationOnce(
      () => new Promise((resolve) => { resolveWaveform = resolve; }),
    );
    const pending = audio.startRecording();
    audio.destroy();
    resolveWaveform(lateUnlisten);
    await pending;
    expect(lateUnlisten).toHaveBeenCalledTimes(1);
    expect(audio.state.state).toBe('idle');
  });

  it('#29.6: pause() and resume() set busy, blocking concurrent stop/cancel, and epoch-fence against destroy()', async () => {
    vi.useFakeTimers();
    try {
      await audio.startRecording();
      vi.mocked(stopRecording).mockClear();

      // 1. pause() holds _busy while awaiting pauseRecording -> stop() is blocked.
      let resolvePause!: () => void;
      vi.mocked(pauseRecording).mockImplementationOnce(
        () => new Promise<void>((r) => { resolvePause = r; }),
      );
      const pausePromise = audio.pause();
      expect(audio.busy).toBe(true);
      expect(await audio.stop()).toBeNull();
      expect(stopRecording).not.toHaveBeenCalled();

      resolvePause();
      await pausePromise;
      expect(audio.busy).toBe(false);
      expect(audio.state.state).toBe('paused');

      // 2. resume() holds _busy while awaiting resumeRecording -> stop() is blocked,
      // and destroy() mid-resume prevents overwriting state or leaking a 1s timer.
      let resolveResume!: () => void;
      vi.mocked(resumeRecording).mockImplementationOnce(
        () => new Promise<void>((r) => { resolveResume = r; }),
      );
      const resumePromise = audio.resume();
      expect(audio.busy).toBe(true);
      expect(await audio.stop()).toBeNull();
      expect(stopRecording).not.toHaveBeenCalled();

      const elapsedBeforeDestroy = audio.state.elapsed;
      audio.destroy();
      resolveResume();
      await resumePromise;
      expect(audio.busy).toBe(false);
      // Stale resume must NOT flip state back to 'recording' or start a ticking timer.
      expect(audio.state.state).toBe('paused');
      vi.advanceTimersByTime(3000);
      expect(audio.state.elapsed).toBe(elapsedBeforeDestroy);
    } finally {
      vi.useRealTimers();
    }
  });

  it('#29.6: destroy() mid-startRecording prevents state transition and timer leak', async () => {
    vi.useFakeTimers();
    try {
      let resolveStart: ((id: string) => void) | null = null;
      vi.mocked(startRecording).mockImplementationOnce(
        () => new Promise<string>((r) => { resolveStart = r; }),
      );
      const pending = audio.startRecording();
      for (let i = 0; i < 10 && !resolveStart; i++) {
        await Promise.resolve();
      }
      expect(resolveStart).toBeTypeOf('function');
      // Listeners are subscribed and audioApi.startRecording() is in flight; destroy fires now.
      audio.destroy();
      resolveStart!('rec-late');
      await pending;

      expect(audio.busy).toBe(false);
      expect(audio.state.state).toBe('idle');
      vi.advanceTimersByTime(3000);
      expect(audio.state.elapsed).toBe(0);
    } finally {
      vi.useRealTimers();
    }
  });

  it('#29.6: rehydrate() aborts cleanly when destroy() or startRecording() races getRecordingState()', async () => {
    vi.useFakeTimers();
    try {
      let resolveSnap!: (v: Awaited<ReturnType<typeof getRecordingState>>) => void;
      vi.mocked(getRecordingState).mockImplementationOnce(
        () => new Promise((r) => { resolveSnap = r; }),
      );
      const rehydratePromise = audio.rehydrate();
      audio.destroy();
      resolveSnap({ active: true, recording_id: 'rec-stale-orphan', elapsed_secs: 40, paused: false });
      await rehydratePromise;

      expect(audio.state.state).toBe('idle');
      expect(audio.state.lastRecordingId).toBeNull();
      vi.advanceTimersByTime(3000);
      expect(audio.state.elapsed).toBe(0);
    } finally {
      vi.useRealTimers();
    }
  });

  it('clearLastRecordingIf resets stopped state to idle when matching, while leaving live capture and unrelated recordings untouched', async () => {
    await audio.startRecording();
    await audio.stop();
    expect(audio.state.state).toBe('stopped');
    expect(audio.state.lastRecordingId).toBe('rec-123');
    expect(audio.state.lastRecordingHealth).not.toBeNull();

    // Non-matching ID leaves stopped state intact.
    audio.clearLastRecordingIf(['other-id']);
    expect(audio.state.state).toBe('stopped');
    expect(audio.state.lastRecordingId).toBe('rec-123');

    // Matching ID clears id + health and resets 'stopped' -> 'idle'.
    audio.clearLastRecordingIf(['rec-123']);
    expect(audio.state.state).toBe('idle');
    expect(audio.state.lastRecordingId).toBeNull();
    expect(audio.state.lastRecordingHealth).toBeNull();

    // Live capture ('recording' / 'paused') is never cleared.
    await audio.startRecording();
    expect(audio.state.state).toBe('recording');
    audio.clearLastRecordingIf(['rec-123']);
    expect(audio.state.state).toBe('recording');
    expect(audio.state.lastRecordingId).toBe('rec-123');
    audio.destroy();
  });
});
