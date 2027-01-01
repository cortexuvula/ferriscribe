import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import * as translationApi from '../api/translation';
import type {
  TranslationEntry,
  TranslationLanguage,
  TranslationSpeaker,
} from '../api/translation';
import { formatError } from '../types/errors';
import { OfflineCancelled } from '../api/invokeWithOfflineHandling';

export type TranslationPhase = 'idle' | 'recording' | 'transcribing' | 'translating';

/** Hard cap on a single tap-to-talk capture, in seconds. Guards against a
 *  forgotten tap writing an ever-growing utterance WAV. */
export const MAX_UTTERANCE_SECS = 120;

/** What the tab should do after a language-select change. Extracted as a
 *  pure function so the selection policy is unit-testable independent of
 *  the component wiring. */
export type LanguageChangeDecision =
  | { action: 'none' }
  | { action: 'invalid'; reason: string }
  | { action: 'confirm' }
  | { action: 'apply' };

export function decideLanguageChange(
  provider: string,
  patient: string,
  historyLength: number
): LanguageChangeDecision {
  if (!provider || !patient) return { action: 'none' };
  if (provider === patient) {
    return {
      action: 'invalid',
      reason: 'Patient and physician languages must differ.',
    };
  }
  if (historyLength > 0) return { action: 'confirm' };
  return { action: 'apply' };
}

function isCancelledError(e: unknown): boolean {
  return (
    typeof e === 'object' &&
    e !== null &&
    (e as { kind?: unknown }).kind === 'Cancelled'
  );
}

function isAiProviderError(e: unknown): boolean {
  return (
    typeof e === 'object' &&
    e !== null &&
    (e as { kind?: unknown }).kind === 'AiProvider'
  );
}

/**
 * Singleton store for the Translate tab's conversation state.
 *
 * The backend session (`commands/translation.rs`) is the source of truth;
 * this store mirrors it for the UI and drives the tap-to-talk lifecycle:
 * `capture(speaker)` toggles a capture (idle → recording → transcribing →
 * translating → idle), `cancelCapture()` aborts without STT/LLM, and
 * `submitText` is the typed fallback. The store is a module singleton, so an
 * in-flight utterance keeps completing even if the user switches tabs
 * mid-processing.
 */
class TranslationStore {
  entries = $state<TranslationEntry[]>([]);
  phase = $state<TranslationPhase>('idle');
  activeSpeaker = $state<TranslationSpeaker | null>(null);

  /** Language pair for the session (provider = source, patient = target). */
  providerLang = $state('');
  patientLang = $state('');

  /** Supported-language list, fetched on init (retried if empty). */
  languages = $state<TranslationLanguage[]>([]);

  /** Live level meter for the in-flight capture (~128 peaks per 50 ms). */
  waveform = $state<number[]>([]);
  /** Seconds since the current capture started (wall-clock derived). */
  elapsed = $state(0);
  error = $state<string | null>(null);
  /** Soft, auto-dismissing status message for EXPECTED outcomes (mistimed
   *  tap, silence, nothing heard) — unlike `error`, it never blocks. */
  notice = $state<string | null>(null);
  /** True while a `translation_speak` IPC call is in flight (prevents rapid
   *  double-taps from queueing duplicate uninterruptible OS utterances). */
  speaking = $state(false);
  /** True when a stopped utterance WAV is retained on the backend waiting for
   *  the clinician to Retry (e.g. after returning from Settings) or Discard. */
  pendingRetry = $state(false);
  /** Speaker whose stopped utterance is waiting in `pendingRetry`. */
  pendingRetrySpeaker = $state<TranslationSpeaker | null>(null);

  private waveformUnlisten: UnlistenFn | null = null;
  private progressUnlisten: UnlistenFn | null = null;
  private timer: ReturnType<typeof setInterval> | null = null;
  private visibilityHandler: (() => void) | null = null;
  private captureStartedAt = 0;
  private noticeTimer: ReturnType<typeof setTimeout> | null = null;
  private _busy = $state(false);
  private _starting = $state(false);
  private _stopping = $state(false);
  private _cancelling = $state(false);
  private _captureSlotActive = $state(false);
  private initPromise: Promise<void> | null = null;
  private initEpoch = 0;
  private waveformEpoch = 0;
  private captureEpoch = 0;
  private sessionEpoch = 0;
  /** Whether the backend session exists (it dies with the app process).
   *  Non-reactive — only action paths consult it, via ensureSession(). */
  private sessionActive = false;

  /** Reactive busy flag — true while any async capture/session/clear IPC is
   *  resolving (including the pre-recording gap before `phase` leaves `'idle'`). */
  get busy(): boolean {
    return this._busy;
  }

  /** True while `capture()` is starting the microphone / opening the capture
   *  slot (before `phase` transitions to `'recording'`). Lets the UI enable
   *  Cancel / Escape during startup without showing a processing status. */
  get starting(): boolean {
    return this._starting;
  }

  /** True while `cancelCapture()` is awaiting backend teardown. */
  get cancelling(): boolean {
    return this._cancelling;
  }

  /** True while the Translate tab is acquiring, holding, or releasing the
   *  app-wide microphone slot (`recording_active`). Read by RecordTab and
   *  RecordingHeader so medical recording cannot race translation capture. */
  get captureActive(): boolean {
    return this.phase === 'recording' || this._captureSlotActive;
  }

  /** Show a soft notice that dismisses itself after a few seconds. */
  setNotice(message: string, durationMs = 4000) {
    if (this.noticeTimer) clearTimeout(this.noticeTimer);
    this.notice = message;
    this.noticeTimer = setTimeout(() => {
      this.notice = null;
      this.noticeTimer = null;
    }, durationMs);
  }

  dismissNotice() {
    if (this.noticeTimer) clearTimeout(this.noticeTimer);
    this.noticeTimer = null;
    this.notice = null;
  }

  /** One-time listener setup + language catalog load (retried if empty) +
   *  session/capture rehydration when idle. Deduplicates concurrent mounts. */
  async init(): Promise<void> {
    if (this.initPromise) return this.initPromise;
    const epoch = this.initEpoch;
    const run = (async () => {
      if (!this.progressUnlisten) {
        try {
          const unlisten = await listen<string>('translation-progress', (event) => {
            const stage = event.payload;
            // Gate strictly on `this._stopping` (an active stopCapture()
            // pipeline) so late or stray progress events while idle, starting,
            // recording, or cancelled can never flip `phase` into a stuck
            // processing status.
            if (
              this._stopping &&
              (stage === 'transcribing' || stage === 'translating')
            ) {
              this.phase = stage;
            }
          });
          if (epoch !== this.initEpoch) {
            unlisten();
            return;
          }
          this.progressUnlisten = unlisten;
        } catch {
          // Events are cosmetic (phase labels); failure is non-fatal.
        }
      }
      if (this.languages.length === 0) {
        try {
          const langs = await translationApi.supportedLanguages();
          if (epoch !== this.initEpoch) return;
          this.languages = langs;
        } catch (e) {
          if (epoch !== this.initEpoch) return;
          this.error = formatError(e) || 'Could not load supported languages';
        }
      }
      if (epoch !== this.initEpoch) return;
      if (this.phase === 'idle' && !this._busy) {
        await this.rehydrate();
      }
    })();

    this.initPromise = run;
    try {
      await run;
    } finally {
      if (this.initPromise === run) {
        this.initPromise = null;
      }
    }
  }

  /** Pull the backend session (and any active capture or pending retry after a
   *  webview reload) back into view. Fenced by `sessionEpoch` so a stale
   *  snapshot cannot resurrect cleared entries or clobber a restarted session. */
  async rehydrate() {
    const epoch = this.initEpoch;
    const captureEpoch = this.captureEpoch;
    const sessionEpoch = this.sessionEpoch;
    try {
      const session = await translationApi.getSession();
      if (epoch !== this.initEpoch || sessionEpoch !== this.sessionEpoch) return;
      this.sessionActive = !!session;
      if (session) {
        this.entries = session.history;
        this.providerLang = session.source_lang;
        this.patientLang = session.target_lang;
        if (
          captureEpoch === this.captureEpoch &&
          this.phase === 'idle' &&
          !this._busy &&
          !this._starting &&
          !this._cancelling
        ) {
          if (session.capture_active) {
            this.pendingRetry = false;
            this.pendingRetrySpeaker = null;
            const startedAt = session.capture_started_at_ms ?? Date.now();
            const subscribed = await this.subscribeWaveform();
            if (
              !subscribed ||
              epoch !== this.initEpoch ||
              sessionEpoch !== this.sessionEpoch ||
              captureEpoch !== this.captureEpoch ||
              this.phase !== 'idle' ||
              this._busy ||
              this._starting ||
              this._cancelling
            ) {
              if (
                subscribed &&
                epoch === this.initEpoch &&
                captureEpoch === this.captureEpoch
              ) {
                this.teardownWaveform();
              }
              return;
            }
            this.activeSpeaker = session.capture_speaker ?? null;
            this.phase = 'recording';
            this._captureSlotActive = true;
            this.waveform = [];
            this.elapsed = Math.max(0, Math.floor((Date.now() - startedAt) / 1000));
            this.startTimer(startedAt);
            this.checkAutoStop();
          } else if (session.pending_retry) {
            this.pendingRetry = true;
            this.pendingRetrySpeaker = session.pending_retry_speaker ?? null;
          } else {
            this.pendingRetry = false;
            this.pendingRetrySpeaker = null;
          }
        }
      } else if (this.phase === 'idle') {
        this.entries = [];
        this.pendingRetry = false;
        this.pendingRetrySpeaker = null;
      }
    } catch {
      // No session yet — normal on first open.
    }
  }

  /** Ensure a backend session exists before an utterance. Sessions die with
   *  the app process, so after a restart the first capture/typed utterance
   *  starts one on demand instead of failing with "no session". */
  private async ensureSession(expectedCaptureEpoch?: number): Promise<boolean> {
    if (this.sessionActive) return true;
    const initEpoch = this.initEpoch;
    ++this.sessionEpoch;
    if (!this.providerLang || !this.patientLang) {
      if (
        initEpoch === this.initEpoch &&
        (expectedCaptureEpoch === undefined ||
          expectedCaptureEpoch === this.captureEpoch)
      ) {
        this.error = 'Pick both languages before translating.';
      }
      return false;
    }
    try {
      await translationApi.startSession(this.patientLang, this.providerLang);
      if (initEpoch !== this.initEpoch) return false;
      this.sessionActive = true;
      return true;
    } catch (e) {
      if (
        initEpoch === this.initEpoch &&
        (expectedCaptureEpoch === undefined ||
          expectedCaptureEpoch === this.captureEpoch)
      ) {
        this.error = formatError(e) || 'Could not start the translation session';
      }
      return false;
    }
  }

  /** Start (or restart with new languages) the backend session. Returns true
   *  iff the backend accepted the new pair; leaves store languages intact on
   *  failure or busy rejection. */
  async restartSession(providerLang: string, patientLang: string): Promise<boolean> {
    if (this._busy || this.phase !== 'idle') return false;
    ++this.sessionEpoch;
    this._busy = true;
    try {
      await translationApi.startSession(patientLang, providerLang);
      this.providerLang = providerLang;
      this.patientLang = patientLang;
      this.sessionActive = true;
      this.entries = [];
      this.pendingRetry = false;
      this.pendingRetrySpeaker = null;
      this.error = null;
      return true;
    } catch (e) {
      this.error = formatError(e) || 'Could not start the translation session';
      return false;
    } finally {
      this._busy = false;
    }
  }

  private startTimer(startedAtMs = Date.now()) {
    this.clearTimer();
    this.captureStartedAt = startedAtMs;
    const syncElapsed = () => {
      if (this.phase !== 'recording') return;
      this.elapsed = Math.max(0, Math.floor((Date.now() - this.captureStartedAt) / 1000));
      this.checkAutoStop();
    };
    this.timer = setInterval(syncElapsed, 1000);
    if (typeof document !== 'undefined') {
      this.visibilityHandler = () => {
        if (document.visibilityState === 'visible') {
          syncElapsed();
        }
      };
      document.addEventListener('visibilitychange', this.visibilityHandler);
    }
  }

  /** A single conversational utterance should never run for minutes — a
   *  forgotten tap would otherwise write an ever-growing WAV with no UI to
   *  stop it (the tab can be hidden while the singleton store keeps
   *  capturing). At the cap the capture is stopped and processed like a
   *  manual tap. Extracted from the timer tick for testability. */
  checkAutoStop() {
    if (this.phase === 'recording' && !this._busy && this.elapsed >= MAX_UTTERANCE_SECS) {
      this.setNotice('Capture stopped automatically — utterances are capped at 2 minutes.');
      void this.stopCapture();
    }
  }

  private clearTimer() {
    if (this.timer) {
      clearInterval(this.timer);
      this.timer = null;
    }
    if (this.visibilityHandler && typeof document !== 'undefined') {
      document.removeEventListener('visibilitychange', this.visibilityHandler);
      this.visibilityHandler = null;
    }
  }

  /** Subscribe to waveform events with epoch fencing so a teardown/destroy
   *  racing the async `listen()` call can never leak a stale listener. */
  private async subscribeWaveform(): Promise<boolean> {
    this.teardownWaveform();
    const epoch = this.waveformEpoch;
    const unlisten = await listen<number[]>('waveform-data', (event) => {
      this.waveform = [...this.waveform, ...event.payload].slice(-256);
    });
    if (epoch !== this.waveformEpoch) {
      unlisten();
      return false;
    }
    this.waveformUnlisten = unlisten;
    return true;
  }

  private teardownWaveform() {
    ++this.waveformEpoch;
    this.waveformUnlisten?.();
    this.waveformUnlisten = null;
  }

  /** Tap-to-talk toggle: starts a capture for `speaker`, or stops the
   *  in-flight one and processes it (transcribe → translate → append). */
  async capture(speaker: TranslationSpeaker) {
    if (this.phase === 'recording') {
      await this.stopCapture();
      return;
    }
    // Language requirements live in ensureSession() so the user gets the
    // "Pick both languages" hint instead of a silent no-op.
    if (this.phase !== 'idle' || this._busy || this.pendingRetry) return;
    const myEpoch = ++this.captureEpoch;
    this._busy = true;
    this._starting = true;
    this._captureSlotActive = true;
    try {
      // A session is required for the STT language hint and translation
      // direction — start one on demand (sessions die with the app).
      if (!(await this.ensureSession(myEpoch))) {
        if (myEpoch === this.captureEpoch) {
          this._captureSlotActive = false;
        }
        return;
      }
      if (myEpoch !== this.captureEpoch) return;

      const subscribed = await this.subscribeWaveform();
      if (!subscribed || myEpoch !== this.captureEpoch) {
        if (myEpoch === this.captureEpoch) {
          this._captureSlotActive = false;
        }
        return;
      }

      await translationApi.captureStart(speaker);
      if (myEpoch !== this.captureEpoch) {
        // Cancelled or superseded while startup was in flight — never enter
        // 'recording' or start the elapsed timer.
        // Race A: if `cancelCapture()` is still in flight (`_cancelling` or
        // `_busy`), it owns backend teardown — never fire a duplicate untracked
        // `captureCancel()` that could kill a subsequent capture.
        // Race B: if `cancelCapture()` already returned (out-of-order IPC where
        // cancel ran before `captureStart` claimed Starting), bump
        // `captureEpoch` and hold `_busy`, `_cancelling`, and
        // `_captureSlotActive` until defensive teardown settles so no new
        // capture can race or be killed by it.
        if (
          this.phase === 'idle' &&
          !this._starting &&
          !this._stopping &&
          !this._cancelling &&
          !this._busy
        ) {
          const cleanupEpoch = ++this.captureEpoch;
          this._busy = true;
          this._cancelling = true;
          this._captureSlotActive = true;
          try {
            await translationApi.captureCancel().catch(() => {});
          } finally {
            if (cleanupEpoch === this.captureEpoch) {
              this._cancelling = false;
              this._captureSlotActive = false;
              this._busy = false;
            }
          }
        }
        return;
      }
      this.activeSpeaker = speaker;
      this.phase = 'recording';
      this.elapsed = 0;
      this.waveform = [];
      this.error = null;
      this.startTimer(Date.now());
    } catch (e) {
      if (myEpoch !== this.captureEpoch) {
        // Cancelled during startup — cancelCapture() owns teardown; never
        // overwrite newer state or surface a stale cancellation/device error.
        return;
      }
      this._captureSlotActive = false;
      this.teardownWaveform();
      this.handleError(e, 'Could not start the microphone');
    } finally {
      if (myEpoch === this.captureEpoch) {
        this._starting = false;
        this._busy = false;
      }
    }
  }

  private async runCaptureStop(speaker: TranslationSpeaker | null): Promise<boolean> {
    const myEpoch = ++this.captureEpoch;
    ++this.sessionEpoch;
    this._busy = true;
    this._stopping = true;
    this.clearTimer();
    this.teardownWaveform();
    // Optimistically advance the phase; the backend's progress events
    // ("transcribing" → "translating") refine it from here.
    this.activeSpeaker = speaker;
    this.phase = 'transcribing';
    this.waveform = [];
    try {
      const result = await translationApi.captureStop();
      if (myEpoch !== this.captureEpoch) return false;
      this.pendingRetry = false;
      this.pendingRetrySpeaker = null;
      if (result.entry) {
        this.entries = [...this.entries, result.entry];
        this.error = null;
      } else if (result.note) {
        // Expected unusable capture (tap too short, silence, nothing
        // heard) — a retry hint, not a failure.
        this.setNotice(result.note);
      }
      return true;
    } catch (e) {
      if (myEpoch !== this.captureEpoch) return false;
      if (e instanceof OfflineCancelled && e.reason === 'opened_settings') {
        // Clinician clicked "Open Settings" from the offline dialog: keep the
        // stopped WAV retained on the backend so they can Retry on return.
        this.pendingRetry = true;
        this.pendingRetrySpeaker = speaker;
        this.error = null;
        this.setNotice(
          'Your recording is saved — click Retry translation once you return from Settings.',
          8000
        );
        return false;
      }
      if (isAiProviderError(e)) {
        // Missing AI/translation model or unconfigured provider: backend
        // preserved the stopped WAV in StoppedPendingRetry — keep it so the
        // clinician can configure a model in Settings and click Retry.
        this.pendingRetry = true;
        this.pendingRetrySpeaker = speaker;
        this.handleError(e, 'Could not process that utterance');
        return false;
      }
      // Explicit Cancel (`OfflineCancelled('cancel')`), retries exhausted, or
      // non-retryable terminal error: discard any retained WAV on the backend
      // so PHI is shredded cleanly before returning to idle.
      this.pendingRetry = false;
      this.pendingRetrySpeaker = null;
      await translationApi.captureCancel().catch(() => {});
      if (myEpoch !== this.captureEpoch) return false;
      this.handleError(e, 'Could not process that utterance');
      return false;
    } finally {
      if (myEpoch === this.captureEpoch) {
        this.phase = 'idle';
        this.activeSpeaker = null;
        this._stopping = false;
        this._captureSlotActive = false;
        this._busy = false;
      }
    }
  }

  private async stopCapture() {
    if (this._busy) return;
    await this.runCaptureStop(this.activeSpeaker);
  }

  /** Retry transcribing/translating a stopped utterance WAV retained on the
   *  backend (e.g. after returning from Settings). */
  async retryPendingUtterance(): Promise<boolean> {
    if (!this.pendingRetry || this._busy || this.phase !== 'idle') return false;
    this.error = null;
    this.dismissNotice();
    return this.runCaptureStop(this.pendingRetrySpeaker);
  }

  /** Explicitly discard and shred a retained stopped utterance WAV. */
  async discardPendingUtterance(): Promise<boolean> {
    if (!this.pendingRetry || this._busy || this.phase !== 'idle') return false;
    const myEpoch = ++this.captureEpoch;
    ++this.sessionEpoch;
    this._busy = true;
    this._cancelling = true;
    try {
      await translationApi.captureCancel();
      if (myEpoch !== this.captureEpoch) return false;
      this.pendingRetry = false;
      this.pendingRetrySpeaker = null;
      this.error = null;
      this.dismissNotice();
      return true;
    } catch (e) {
      if (myEpoch !== this.captureEpoch) return false;
      this.handleError(e, 'Could not discard the recording');
      return false;
    } finally {
      if (myEpoch === this.captureEpoch) {
        this._cancelling = false;
        this._busy = false;
      }
    }
  }

  /** Cancel an active or starting capture without running STT or LLM (e.g.
   *  wrong speaker button tapped, or Cancel/Escape during mic startup).
   *  Returns true when cancellation succeeded. */
  async cancelCapture(): Promise<boolean> {
    const canCancelRecording = this.phase === 'recording' && !this._busy;
    const canCancelStarting = this._starting && !this._cancelling;
    if (!canCancelRecording && !canCancelStarting) return false;

    const cancelEpoch = ++this.captureEpoch;
    this._starting = false;
    this._stopping = false;
    this._cancelling = true;
    this._busy = true;
    this.clearTimer();
    this.teardownWaveform();
    this.waveform = [];
    this.phase = 'idle';
    this.activeSpeaker = null;
    this.elapsed = 0;
    try {
      await translationApi.captureCancel();
      if (cancelEpoch !== this.captureEpoch) return false;
      this.error = null;
      return true;
    } catch (e) {
      if (cancelEpoch !== this.captureEpoch) return false;
      this.handleError(e, 'Could not cancel the capture');
      return false;
    } finally {
      if (cancelEpoch === this.captureEpoch) {
        this.phase = 'idle';
        this.activeSpeaker = null;
        this.elapsed = 0;
        this._starting = false;
        this._stopping = false;
        this._cancelling = false;
        this._captureSlotActive = false;
        this._busy = false;
      }
    }
  }

  /** Typed-input fallback: translate `text` as if `speaker` said it. Returns
   *  true iff the utterance was translated and appended (callers clear their
   *  input box only on true so failed/busy attempts preserve typed text). */
  async submitText(speaker: TranslationSpeaker, text: string): Promise<boolean> {
    const trimmed = text.trim();
    if (!trimmed || this.phase !== 'idle' || this._busy) return false;
    ++this.sessionEpoch;
    this._busy = true;
    try {
      if (!(await this.ensureSession())) return false;
      this.activeSpeaker = speaker;
      this.phase = 'translating';
      const entry = await translationApi.textUtterance(speaker, trimmed);
      this.entries = [...this.entries, entry];
      this.error = null;
      return true;
    } catch (e) {
      this.handleError(e, 'Could not translate that text');
      return false;
    } finally {
      this.phase = 'idle';
      this.activeSpeaker = null;
      this._busy = false;
    }
  }

  /** Clear the conversation (component confirms when history exists). Holds
   *  `_busy` across the full clear; cancels any active recording directly
   *  without wasting STT/LLM compute. */
  async clear(): Promise<boolean> {
    if (this._busy) return false;
    ++this.sessionEpoch;
    this._busy = true;
    const wasRecording = this.phase === 'recording';
    try {
      if (wasRecording) {
        this.clearTimer();
        this.teardownWaveform();
        this.waveform = [];
        await translationApi.captureCancel();
      }
      await translationApi.clearSession();
      this.sessionActive = false;
      this.entries = [];
      this.pendingRetry = false;
      this.pendingRetrySpeaker = null;
      this.error = null;
      return true;
    } catch (e) {
      this.error = formatError(e) || 'Could not clear the session';
      return false;
    } finally {
      if (wasRecording) {
        this.phase = 'idle';
        this.activeSpeaker = null;
        this.elapsed = 0;
        this._captureSlotActive = false;
      }
      this._busy = false;
    }
  }

  /** Export the conversation as a plain-text transcript. */
  async exportText(): Promise<string | null> {
    try {
      const text = await translationApi.exportSession();
      this.error = null;
      return text;
    } catch (e) {
      this.error = formatError(e) || 'Could not export the conversation';
      return null;
    }
  }

  /** Speak an entry's translated text aloud in its target language
   *  (patient hears the provider's words in their language, and vice
   *  versa). Debounced by `speaking` while the IPC call resolves. */
  async speak(entry: TranslationEntry): Promise<void> {
    if (this.speaking) return;
    this.speaking = true;
    try {
      await translationApi.speak(entry.translated, entry.target_lang);
      this.error = null;
    } catch (e) {
      this.error = formatError(e) || 'Speech playback failed';
    } finally {
      this.speaking = false;
    }
  }

  private handleError(e: unknown, fallback: string) {
    if (e instanceof OfflineCancelled || isCancelledError(e)) {
      // The shared retry dialog or user cancel already explained; settle
      // quietly without an error banner.
      this.phase = 'idle';
      this.activeSpeaker = null;
      return;
    }
    this.error = formatError(e) || fallback;
  }

  destroy() {
    ++this.initEpoch;
    ++this.captureEpoch;
    ++this.sessionEpoch;
    this.initPromise = null;
    this.clearTimer();
    this.teardownWaveform();
    this.progressUnlisten?.();
    this.progressUnlisten = null;
    if (this.noticeTimer) clearTimeout(this.noticeTimer);
    this.noticeTimer = null;
    this.notice = null;
    this.error = null;
    this.phase = 'idle';
    this.activeSpeaker = null;
    this.elapsed = 0;
    this.waveform = [];
    this.entries = [];
    this.providerLang = '';
    this.patientLang = '';
    this.speaking = false;
    this.pendingRetry = false;
    this.pendingRetrySpeaker = null;
    // Release the re-entrancy guards and session flag too — destroy()
    // doubles as the test reset for this singleton, and a test that fails
    // mid-await would otherwise wedge _busy true for every later test.
    this._busy = false;
    this._starting = false;
    this._stopping = false;
    this._cancelling = false;
    this._captureSlotActive = false;
    this.sessionActive = false;
  }
}

export const translation = new TranslationStore();
