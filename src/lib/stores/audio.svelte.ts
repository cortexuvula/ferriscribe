import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import * as audioApi from '../api/audio';
import type { AudioHealthEvent, StopRecordingResult } from '../api/audio';
import { log } from '../api/logging';
import { formatError, isTauriError } from '../types/errors';
import { sanitizedErr } from '../utils/sanitizedErr';

export type RecordingState = 'idle' | 'recording' | 'paused' | 'stopped';

export interface AudioStoreState {
  state: RecordingState;
  elapsed: number;
  /** Latest watchdog snapshot (null when not recording). */
  health: AudioHealthEvent | null;
  deviceName: string | null;
  lastRecordingId: string | null;
  /** Watchdog verdict returned by the last stop (id + health summary). */
  lastRecordingHealth: StopRecordingResult | null;
  error: string | null;
}

const initialState: AudioStoreState = {
  state: 'idle',
  elapsed: 0,
  health: null,
  deviceName: null,
  lastRecordingId: null,
  lastRecordingHealth: null,
  error: null,
};

class AudioStore {
  state = $state<AudioStoreState>({
    state: 'idle',
    elapsed: 0,
    health: null,
    deviceName: null,
    lastRecordingId: null,
    lastRecordingHealth: null,
    error: null,
  });

  /** Dedicated reactive signal for ~30 Hz waveform frames so high-frequency
   *  updates do not clone `state` or re-render non-waveform header consumers. */
  waveformData = $state<number[]>([]);

  // Private non-reactive internal state
  private timer: ReturnType<typeof setInterval> | null = null;
  private waveformUnlisten: UnlistenFn | null = null;
  private healthUnlisten: UnlistenFn | null = null;
  private listenerEpoch = 0;
  private transitionEpoch = 0;
  private _busy = $state(false);

  private clearTimer() {
    if (this.timer !== null) {
      clearInterval(this.timer);
      this.timer = null;
    }
  }

  /** True while a start/stop/cancel is resolving on the backend. Callers
   *  gate user actions on this (e.g. RecordTab's Process button) so they
   *  can't race the optimistic UI — clicking Process mid-stop would hit a
   *  row the backend hasn't inserted yet. */
  get busy(): boolean {
    return this._busy;
  }

  /** Unsubscribe both capture-event listeners (waveform + health). */
  private teardownListeners() {
    ++this.listenerEpoch;
    if (this.waveformUnlisten) {
      this.waveformUnlisten();
      this.waveformUnlisten = null;
    }
    if (this.healthUnlisten) {
      this.healthUnlisten();
      this.healthUnlisten = null;
    }
  }

  /** Subscribe to the backend capture events (waveform visualizer + the
   *  ~1 Hz audio-health watchdog). Must be called BEFORE startRecording so
   *  no early frames are missed. Cleans up stale listeners first and fences
   *  against teardown/destroy racing the async `listen()` calls. */
  private async subscribeCaptureEvents(): Promise<boolean> {
    this.teardownListeners();
    const epoch = this.listenerEpoch;
    const waveformUnlisten = await listen<number[]>('waveform-data', (event) => {
      this.waveformData = [...this.waveformData, ...event.payload].slice(-256);
    });
    if (epoch !== this.listenerEpoch) {
      waveformUnlisten();
      return false;
    }
    this.waveformUnlisten = waveformUnlisten;

    const healthUnlisten = await listen<AudioHealthEvent>('audio-health', (event) => {
      this.state = { ...this.state, health: event.payload };
    });
    if (epoch !== this.listenerEpoch) {
      healthUnlisten();
      this.teardownListeners();
      return false;
    }
    this.healthUnlisten = healthUnlisten;
    return true;
  }

  /**
   * Tear down all background resources (elapsed-seconds timer + event
   * listeners). Called from App.svelte onDestroy so a webview reload or app
   * exit doesn't orphan the interval or the Tauri event listeners. Safe to
   * call when idle — everything is null-checked.
   */
  destroy() {
    ++this.transitionEpoch;
    this.clearTimer();
    this.teardownListeners();
  }

  private startTimer() {
    this.clearTimer();
    this.timer = setInterval(() => {
      this.state = { ...this.state, elapsed: this.state.elapsed + 1 };
    }, 1000);
  }

  async startRecording(device: string | null = null) {
    if (this._busy) return;
    this._busy = true;
    const epoch = ++this.transitionEpoch;
    try {
      // Subscribe to waveform + health events BEFORE starting recording.
      const subscribed = await this.subscribeCaptureEvents();
      if (!subscribed || epoch !== this.transitionEpoch) {
        if (subscribed) this.teardownListeners();
        return;
      }
      const listenerEpochAfterSub = this.listenerEpoch;

      const recordingId = await audioApi.startRecording();
      if (
        epoch !== this.transitionEpoch ||
        listenerEpochAfterSub !== this.listenerEpoch
      ) {
        // destroy() or another transition raced startRecording() — never
        // mutate state or launch a leaked 1s timer after teardown.
        this.teardownListeners();
        return;
      }
      log.info('Recording started', { recordingId, device: device ?? 'default' });
      this.waveformData = [];
      this.state = {
        ...this.state,
        state: 'recording',
        elapsed: 0,
        health: null,
        deviceName: device,
        lastRecordingId: recordingId,
        // Clear the previous recording's verdict — a stale one must never
        // be consulted for this recording (the silence dialog reads it).
        lastRecordingHealth: null,
        error: null,
      };
      this.startTimer();
    } catch (e) {
      if (epoch !== this.transitionEpoch) return;
      const message = formatError(e);
      log.error('Failed to start recording', {
        error: sanitizedErr(e),
        ...(isTauriError(e) ? { errorKind: e.kind } : {}),
        device: device ?? 'default',
      });
      this.teardownListeners();
      this.state = {
        ...this.state,
        error: message || 'Failed to start recording',
      };
    } finally {
      this._busy = false;
    }
  }

  async pause() {
    if (this._busy || this.state.state !== 'recording') return;
    this._busy = true;
    const epoch = ++this.transitionEpoch;
    try {
      await audioApi.pauseRecording();
      if (epoch !== this.transitionEpoch) return;
      this.clearTimer();
      this.state = { ...this.state, state: 'paused' };
    } catch (e) {
      if (epoch !== this.transitionEpoch) return;
      this.state = {
        ...this.state,
        error: formatError(e) || 'Failed to pause',
      };
    } finally {
      this._busy = false;
    }
  }

  async resume() {
    if (this._busy || this.state.state !== 'paused') return;
    this._busy = true;
    const epoch = ++this.transitionEpoch;
    try {
      await audioApi.resumeRecording();
      if (epoch !== this.transitionEpoch) return;
      this.state = { ...this.state, state: 'recording' };
      this.startTimer();
    } catch (e) {
      if (epoch !== this.transitionEpoch) return;
      this.state = {
        ...this.state,
        error: formatError(e) || 'Failed to resume',
      };
    } finally {
      this._busy = false;
    }
  }

  /** Stop the recording. Resolves to the backend-confirmed recording id,
   *  or null when the stop failed / was already busy — callers must NOT
   *  launch the pipeline on null (the row may not exist). The backend's
   *  watchdog verdict is kept on `state.lastRecordingHealth` for the
   *  silence-dialog flow. */
  async stop(): Promise<string | null> {
    if (this._busy) return null;
    this._busy = true;
    const epoch = ++this.transitionEpoch;
    this.clearTimer();
    // Stop listening for capture events immediately so the visualizer
    // freezes and health alerts stop.
    this.teardownListeners();
    // Optimistically flip the UI to 'stopped' BEFORE awaiting the backend.
    // This makes the Stop button feel instant — the button set swaps from
    // "Pause/Stop/Cancel" to "New Recording" immediately. The backend stop
    // (drain-thread join + encryption + DB insert) runs concurrently and
    // reconciles lastRecordingId when done.
    this.waveformData = []; // clear the visualizer so it returns to a flat line
    this.state = {
      ...this.state,
      state: 'stopped',
      health: null,
      lastRecordingId: this.state.lastRecordingId, // keep existing until backend confirms
    };
    try {
      const result = await audioApi.stopRecording();
      log.info('Recording stopped', {
        recordingId: result.recording_id,
        isSilent: result.is_silent,
        signalSecs: result.signal_secs,
      });
      if (epoch === this.transitionEpoch) {
        // Reconcile with the actual recording ID from the backend.
        this.state = {
          ...this.state,
          lastRecordingId: result.recording_id,
          lastRecordingHealth: result,
        };
      }
      return result.recording_id;
    } catch (e) {
      const message = formatError(e);
      log.error('Failed to stop recording', {
        error: sanitizedErr(e),
        ...(isTauriError(e) ? { errorKind: e.kind } : {}),
      });
      if (epoch === this.transitionEpoch) {
        // Signal failure: the backend inserts the recording row at stop time, so
        // a failed stop means no row exists. Clear lastRecordingId / verdict and
        // return to 'idle' so RecordingStateCards never offers "Process Recording"
        // against a nonexistent recording.
        this.state = {
          ...this.state,
          state: 'idle',
          lastRecordingId: null,
          lastRecordingHealth: null,
          error: message || 'Failed to stop recording',
        };
      }
      return null;
    } finally {
      this._busy = false;
    }
  }

  async cancel() {
    if (this._busy) return;
    this._busy = true;
    const epoch = ++this.transitionEpoch;
    this.clearTimer();
    try {
      await audioApi.cancelRecording();
    } catch (_e) {
      // Best-effort — even if backend fails, reset the frontend state
    } finally {
      this.teardownListeners();
      if (epoch === this.transitionEpoch) {
        this.waveformData = [];
        this.state = { ...initialState };
      }
      this._busy = false;
    }
  }

  reset() {
    if (this._busy) return;
    ++this.transitionEpoch;
    this.clearTimer();
    this.teardownListeners();
    this.waveformData = [];
    this.state = { ...initialState };
  }

  /** Clear `lastRecordingId` (and its health verdict) when that recording has
   *  been trashed or permanently purged, so RecordTab never points "Process
   *  Recording" at a recording that is no longer active. When `state` was
   *  `'stopped'`, resets to `'idle'` so stale "Your recording has been saved"
   *  copy does not linger for a trashed/purged recording. Never touches an
   *  in-progress live capture (`recording` / `paused`). */
  clearLastRecordingIf(ids: Iterable<string>): void {
    const current = this.state.lastRecordingId;
    if (!current || this.state.state === 'recording' || this.state.state === 'paused') {
      return;
    }
    for (const id of ids) {
      if (id === current) {
        this.state = {
          ...this.state,
          state: this.state.state === 'stopped' ? 'idle' : this.state.state,
          lastRecordingId: null,
          lastRecordingHealth: null,
        };
        return;
      }
    }
  }

  pushWaveform(data: number[]) {
    this.waveformData = [...this.waveformData, ...data].slice(-256);
  }

  /** Recover state from the backend on startup — if a recording is still
   *  running (e.g. after a webview reload), rehydrate the store so the Stop
   *  button is visible and the timer keeps ticking. A paused capture keeps
   *  its paused state (and its timer stays stopped) so elapsed doesn't
   *  drift from the pause-aware duration the backend will persist. */
  async rehydrate() {
    if (this._busy) return;
    const epoch = this.transitionEpoch;
    try {
      const snap = await audioApi.getRecordingState();
      if (epoch !== this.transitionEpoch || this._busy) return;
      if (!snap.active || !snap.recording_id) return;

      // Re-subscribe to capture events (waveform + health) — the backend
      // emitter task keeps running across webview reloads.
      const subscribed = await this.subscribeCaptureEvents();
      if (!subscribed || epoch !== this.transitionEpoch || this._busy) {
        if (subscribed) this.teardownListeners();
        return;
      }

      const initialElapsed = Math.floor(snap.elapsed_secs ?? 0);
      this.waveformData = [];
      this.state = {
        ...this.state,
        state: snap.paused ? 'paused' : 'recording',
        elapsed: initialElapsed,
        health: null,
        lastRecordingId: snap.recording_id,
        error: null,
      };
      if (!snap.paused) {
        this.startTimer();
      }
      log.info('Recovered orphan recording after reload', {
        recordingId: snap.recording_id,
        elapsedSecs: initialElapsed,
        paused: snap.paused,
      });
    } catch (e) {
      if (epoch !== this.transitionEpoch) return;
      this.teardownListeners();
      log.warn('Could not query recording state on startup', {
        error: sanitizedErr(e),
        ...(isTauriError(e) ? { errorKind: e.kind } : {}),
      });
    }
  }
}

export const audio = new AudioStore();
