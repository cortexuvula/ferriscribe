// @vitest-environment jsdom
import { describe, it, expect, beforeEach, vi } from 'vitest';

// Handler-capturing event mock (chat.test.ts pattern) so tests can fire
// `waveform-data` / `translation-progress` with realistic payload shapes.
type CapturedHandler = (event: { event: string; payload: unknown }) => void;
const listeners = vi.hoisted(() => new Map<string, CapturedHandler[]>());
const listenMock = vi.hoisted(() =>
  vi.fn((name: string, handler: CapturedHandler) => {
    if (!listeners.has(name)) listeners.set(name, []);
    listeners.get(name)!.push(handler);
    return Promise.resolve(() => {
      listeners.set(name, (listeners.get(name) || []).filter((h) => h !== handler));
    });
  })
);
vi.mock('@tauri-apps/api/event', () => ({
  listen: listenMock,
}));

function emit(name: string, payload: unknown) {
  for (const h of listeners.get(name) ?? []) h({ event: name, payload });
}

vi.mock('../api/translation', () => ({
  supportedLanguages: vi.fn(),
  startSession: vi.fn(),
  getSession: vi.fn(),
  clearSession: vi.fn().mockResolvedValue(undefined),
  exportSession: vi.fn(),
  captureStart: vi.fn().mockResolvedValue(undefined),
  captureStop: vi.fn(),
  captureCancel: vi.fn().mockResolvedValue(undefined),
  textUtterance: vi.fn(),
  speak: vi.fn().mockResolvedValue(undefined),
}));
vi.mock('../api/invokeWithOfflineHandling', () => ({
  OfflineCancelled: class extends Error {
    constructor(public reason: 'cancel' | 'opened_settings' = 'cancel') {
      super(`User dismissed offline dialog: ${reason}`);
    }
  },
  invokeWithOfflineHandling: vi.fn(),
}));
vi.mock('../types/errors', () => ({
  formatError: vi.fn((e: unknown) => {
    if (typeof e === 'string') return e;
    if (e instanceof Error) return e.message;
    if (e && typeof e === 'object' && 'message' in e && typeof e.message === 'string') {
      return e.message;
    }
    return String(e);
  }),
}));

const { translation, MAX_UTTERANCE_SECS, decideLanguageChange } = await import(
  './translation.svelte'
);
const { OfflineCancelled } = await import('../api/invokeWithOfflineHandling');

describe('decideLanguageChange', () => {
  it('equal picks are invalid with a reason — not a silent none', () => {
    const decision = decideLanguageChange('en', 'en', 0);
    expect(decision.action).toBe('invalid');
    if (decision.action === 'invalid') {
      expect(decision.reason).toContain('must differ');
    }
  });

  it('incomplete pairs are none (the selection is still recorded by the caller)', () => {
    expect(decideLanguageChange('', 'en', 0).action).toBe('none');
    expect(decideLanguageChange('fr', '', 0).action).toBe('none');
  });

  it('valid pair with history requires confirmation', () => {
    expect(decideLanguageChange('fr', 'en', 3).action).toBe('confirm');
  });

  it('valid pair without history applies immediately', () => {
    expect(decideLanguageChange('fr', 'en', 0).action).toBe('apply');
  });
});

function makeEntry(
  speaker: 'provider' | 'patient',
  original: string,
  translated: string
) {
  return {
    original,
    translated,
    source_lang: speaker === 'provider' ? 'en' : 'zh',
    target_lang: speaker === 'provider' ? 'zh' : 'en',
    timestamp: '2026-09-04T12:00:00Z',
    speaker,
  };
}

describe('TranslationStore', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    listeners.clear();
    translation.destroy();
    translation.entries = [];
    translation.phase = 'idle';
    translation.activeSpeaker = null;
    translation.providerLang = 'en';
    translation.patientLang = 'zh';
    translation.languages = [];
    translation.waveform = [];
    translation.elapsed = 0;
    translation.error = null;
  });

  it('init loads the language list and rehydrates the session', async () => {
    const { supportedLanguages, getSession } = await import('../api/translation');
    vi.mocked(supportedLanguages).mockResolvedValue([
      { code: 'en', name: 'English' },
      { code: 'zh', name: 'Chinese (中文)' },
    ]);
    vi.mocked(getSession).mockResolvedValue({
      source_lang: 'en',
      target_lang: 'es',
      history: [makeEntry('provider', 'Hello', 'Hola')],
      mode: 'bidirectional',
      created_at: '2026-09-04T11:00:00Z',
    });

    await translation.init();

    expect(translation.languages).toHaveLength(2);
    expect(translation.providerLang).toBe('en');
    expect(translation.patientLang).toBe('es');
    expect(translation.entries).toHaveLength(1);
  });

  it('init deduplicates concurrent calls and retries supportedLanguages when empty', async () => {
    const { supportedLanguages, getSession } = await import('../api/translation');
    let resolveLangs!: (v: Array<{ code: string; name: string }>) => void;
    vi.mocked(supportedLanguages).mockImplementationOnce(
      () => new Promise((res) => (resolveLangs = res))
    );
    vi.mocked(getSession).mockResolvedValue(null);

    // Concurrent calls share one in-flight initPromise and register only ONE listener.
    const p1 = translation.init();
    const p2 = translation.init();
    await vi.waitFor(() => expect(resolveLangs).toBeTypeOf('function'));
    resolveLangs([]);
    await Promise.all([p1, p2]);
    expect(listeners.get('translation-progress')).toHaveLength(1);
    expect(translation.languages).toHaveLength(0);

    // Because languages is still empty, a subsequent init() retries supportedLanguages().
    vi.mocked(supportedLanguages).mockResolvedValueOnce([{ code: 'en', name: 'English' }]);
    await translation.init();
    expect(translation.languages).toEqual([{ code: 'en', name: 'English' }]);
    expect(listeners.get('translation-progress')).toHaveLength(1);
  });

  it('init rehydrates an active backend capture after a webview reload', async () => {
    const { supportedLanguages, getSession } = await import('../api/translation');
    vi.mocked(supportedLanguages).mockResolvedValue([{ code: 'en', name: 'English' }]);
    const startedMs = Date.now() - 12_000;
    vi.mocked(getSession).mockResolvedValue({
      source_lang: 'en',
      target_lang: 'es',
      history: [],
      mode: 'bidirectional',
      created_at: '2026-09-04T11:00:00Z',
      capture_active: true,
      capture_speaker: 'patient',
      capture_started_at_ms: startedMs,
    });

    await translation.init();

    expect(translation.phase).toBe('recording');
    expect(translation.activeSpeaker).toBe('patient');
    expect(translation.captureActive).toBe(true);
    expect(translation.elapsed).toBeGreaterThanOrEqual(11);
    expect(listeners.get('waveform-data')).toHaveLength(1);
  });

  it('capture toggles recording → processing → appended entry', async () => {
    const { captureStart, captureStop } = await import('../api/translation');
    vi.mocked(captureStart).mockResolvedValue(undefined);
    const entry = makeEntry('patient', '你好', 'Hello');
    vi.mocked(captureStop).mockResolvedValue({ entry, note: null });

    await translation.capture('patient');
    expect(translation.phase).toBe('recording');
    expect(translation.activeSpeaker).toBe('patient');
    expect(translation.captureActive).toBe(true);
    expect(vi.mocked(captureStart)).toHaveBeenCalledWith('patient');

    emit('waveform-data', [0.1, 0.5, 0.2]);
    expect(translation.waveform).toEqual([0.1, 0.5, 0.2]);

    await translation.capture('patient');
    expect(translation.phase).toBe('idle');
    expect(translation.activeSpeaker).toBeNull();
    expect(translation.captureActive).toBe(false);
    expect(translation.entries).toEqual([entry]);
    expect(listeners.get('waveform-data')).toHaveLength(0);
  });

  it('waveform buffer caps at 256 samples', async () => {
    const { captureStart } = await import('../api/translation');
    vi.mocked(captureStart).mockResolvedValue(undefined);
    await translation.capture('patient');

    emit('waveform-data', Array.from({ length: 200 }, (_, i) => i));
    emit('waveform-data', Array.from({ length: 100 }, (_, i) => 200 + i));
    expect(translation.waveform).toHaveLength(256);
    expect(translation.waveform[0]).toBe(44);
    expect(translation.waveform[255]).toBe(299);
  });

  it('progress events refine the phase during stop and ignore late events while idle', async () => {
    const { supportedLanguages, getSession, captureStart, captureStop } =
      await import('../api/translation');
    vi.mocked(supportedLanguages).mockResolvedValue([]);
    vi.mocked(getSession).mockResolvedValue(null);
    await translation.init();

    // Late/stray progress event while idle must NOT wedge phase.
    emit('translation-progress', 'translating');
    expect(translation.phase).toBe('idle');

    vi.mocked(captureStart).mockResolvedValue(undefined);
    let release!: (v: import('../api/translation').CaptureStopResult) => void;
    vi.mocked(captureStop).mockImplementation(
      () => new Promise((res) => (release = res))
    );

    await translation.capture('provider');
    const stopping = translation.capture('provider');
    expect(translation.phase).toBe('transcribing');

    emit('translation-progress', 'translating');
    expect(translation.phase).toBe('translating');

    release({ entry: makeEntry('provider', 'Hello', '你好'), note: null });
    await stopping;
    expect(translation.phase).toBe('idle');

    // A late event arriving after stopCapture finishes must not re-wedge phase.
    emit('translation-progress', 'transcribing');
    expect(translation.phase).toBe('idle');
  });

  it('exposes reactive busy/captureActive during captureStart and ignores rapid double-taps', async () => {
    const { captureStart } = await import('../api/translation');
    let releaseStart!: () => void;
    vi.mocked(captureStart).mockImplementation(
      () => new Promise<void>((res) => (releaseStart = res))
    );

    const first = translation.capture('patient');
    await vi.waitFor(() => expect(releaseStart).toBeTypeOf('function'));
    expect(translation.busy).toBe(true);
    expect(translation.captureActive).toBe(true);

    // Second tap during busy window must be ignored.
    await translation.capture('patient');
    expect(vi.mocked(captureStart)).toHaveBeenCalledTimes(1);

    releaseStart();
    await first;
    expect(translation.busy).toBe(false);
    expect(translation.phase).toBe('recording');
    expect(translation.captureActive).toBe(true);
  });

  it('cancelCapture aborts active capture without calling captureStop', async () => {
    const { captureStart, captureStop, captureCancel } = await import('../api/translation');
    vi.mocked(captureStart).mockResolvedValue(undefined);

    await translation.capture('patient');
    expect(translation.phase).toBe('recording');

    const ok = await translation.cancelCapture();
    expect(ok).toBe(true);
    expect(vi.mocked(captureCancel)).toHaveBeenCalledTimes(1);
    expect(vi.mocked(captureStop)).not.toHaveBeenCalled();
    expect(translation.phase).toBe('idle');
    expect(translation.activeSpeaker).toBeNull();
    expect(translation.elapsed).toBe(0);
    expect(translation.captureActive).toBe(false);
    expect(listeners.get('waveform-data')).toHaveLength(0);
  });

  it('capture start failure surfaces an error and stays idle', async () => {
    const { captureStart } = await import('../api/translation');
    vi.mocked(captureStart).mockRejectedValue(new Error('mic busy'));

    await translation.capture('patient');
    expect(translation.phase).toBe('idle');
    expect(translation.captureActive).toBe(false);
    expect(translation.error).toContain('mic busy');
    expect(listeners.get('waveform-data')).toHaveLength(0);
  });

  it('capture stop failure surfaces an error without wedging the phase', async () => {
    const { captureStart, captureStop } = await import('../api/translation');
    vi.mocked(captureStart).mockResolvedValue(undefined);
    vi.mocked(captureStop).mockRejectedValue(new Error('no speech'));

    await translation.capture('patient');
    await translation.capture('patient');
    expect(translation.phase).toBe('idle');
    expect(translation.captureActive).toBe(false);
    expect(translation.error).toContain('no speech');
    expect(translation.entries).toHaveLength(0);
  });

  it('submitText sets activeSpeaker while translating and returns true/false accurately', async () => {
    const { textUtterance } = await import('../api/translation');
    const entry = makeEntry('provider', 'Take two pills', '吃两片药');
    let release!: (v: typeof entry) => void;
    vi.mocked(textUtterance).mockImplementationOnce(
      () => new Promise((res) => (release = res))
    );

    const pending = translation.submitText('provider', 'Take two pills');
    await vi.waitFor(() => expect(release).toBeTypeOf('function'));
    expect(translation.phase).toBe('translating');
    expect(translation.activeSpeaker).toBe('provider');
    expect(translation.busy).toBe(true);
    expect(translation.captureActive).toBe(false);

    release(entry);
    await expect(pending).resolves.toBe(true);
    expect(vi.mocked(textUtterance)).toHaveBeenCalledWith('provider', 'Take two pills');
    expect(translation.entries).toEqual([entry]);
    expect(translation.phase).toBe('idle');
    expect(translation.activeSpeaker).toBeNull();
  });

  it('submitText returns false on error and suppresses error banner on OfflineCancelled', async () => {
    const { textUtterance } = await import('../api/translation');
    vi.mocked(textUtterance).mockRejectedValueOnce(new Error('LLM failed'));
    await expect(translation.submitText('provider', 'hello')).resolves.toBe(false);
    expect(translation.error).toContain('LLM failed');
    expect(translation.phase).toBe('idle');

    translation.error = null;
    vi.mocked(textUtterance).mockRejectedValueOnce(new OfflineCancelled('cancel'));
    await expect(translation.submitText('provider', 'hello')).resolves.toBe(false);
    expect(translation.error).toBeNull();
    expect(translation.phase).toBe('idle');
  });

  it('submitText rejects empty input and missing languages', async () => {
    await expect(translation.submitText('provider', '   ')).resolves.toBe(false);
    expect(translation.entries).toHaveLength(0);

    translation.patientLang = '';
    await expect(translation.submitText('provider', 'hello')).resolves.toBe(false);
    expect(translation.entries).toHaveLength(0);
    expect(translation.error).toContain('Pick both languages');
  });

  it('restartSession resets entries on success and preserves languages on failure', async () => {
    const { startSession } = await import('../api/translation');
    vi.mocked(startSession).mockResolvedValueOnce({
      source_lang: 'en',
      target_lang: 'fr',
      history: [],
      mode: 'bidirectional',
      created_at: '2026-09-04T11:00:00Z',
    });
    translation.entries = [makeEntry('provider', 'x', 'y')];

    await expect(translation.restartSession('en', 'fr')).resolves.toBe(true);
    expect(vi.mocked(startSession)).toHaveBeenCalledWith('fr', 'en');
    expect(translation.providerLang).toBe('en');
    expect(translation.patientLang).toBe('fr');
    expect(translation.entries).toHaveLength(0);

    // Failure leaves existing languages intact and returns false.
    vi.mocked(startSession).mockRejectedValueOnce(new Error('backend busy'));
    await expect(translation.restartSession('de', 'es')).resolves.toBe(false);
    expect(translation.providerLang).toBe('en');
    expect(translation.patientLang).toBe('fr');
    expect(translation.error).toContain('backend busy');
  });

  it('clear cancels active recording via captureCancel (not captureStop) and holds busy across clearSession', async () => {
    const { captureStart, captureStop, captureCancel, clearSession } =
      await import('../api/translation');
    vi.mocked(captureStart).mockResolvedValue(undefined);
    let releaseClear!: () => void;
    vi.mocked(clearSession).mockImplementationOnce(
      () => new Promise<void>((res) => (releaseClear = res))
    );

    await translation.capture('patient');
    translation.entries = [makeEntry('provider', 'x', 'y')];

    const clearing = translation.clear();
    await vi.waitFor(() => expect(releaseClear).toBeTypeOf('function'));
    expect(translation.busy).toBe(true);
    expect(vi.mocked(captureCancel)).toHaveBeenCalledTimes(1);
    expect(vi.mocked(captureStop)).not.toHaveBeenCalled();

    releaseClear();
    await expect(clearing).resolves.toBe(true);
    expect(translation.busy).toBe(false);
    expect(translation.phase).toBe('idle');
    expect(translation.entries).toHaveLength(0);
  });

  it('clear empties the conversation via the backend', async () => {
    const { clearSession } = await import('../api/translation');
    translation.entries = [makeEntry('provider', 'x', 'y')];

    await expect(translation.clear()).resolves.toBe(true);

    expect(vi.mocked(clearSession)).toHaveBeenCalled();
    expect(translation.entries).toHaveLength(0);
  });

  it('capture auto-starts the backend session when none exists', async () => {
    const { startSession, captureStart } = await import('../api/translation');
    vi.mocked(startSession).mockResolvedValue({
      source_lang: 'en',
      target_lang: 'zh',
      history: [],
      mode: 'bidirectional',
      created_at: '2026-09-04T11:00:00Z',
    });
    vi.mocked(captureStart).mockResolvedValue(undefined);

    await translation.capture('patient');

    expect(vi.mocked(startSession)).toHaveBeenCalledWith('zh', 'en');
    expect(vi.mocked(captureStart)).toHaveBeenCalled();
    expect(translation.phase).toBe('recording');
  });

  it('capture without both languages surfaces a hint and never starts audio', async () => {
    const { captureStart } = await import('../api/translation');
    translation.providerLang = '';

    await translation.capture('patient');

    expect(translation.error).toContain('Pick both languages');
    expect(vi.mocked(captureStart)).not.toHaveBeenCalled();
    expect(translation.phase).toBe('idle');
  });

  it('clear no-ops while a capture start is still resolving', async () => {
    const { captureStart, clearSession } = await import('../api/translation');
    const release = { start: null as null | (() => void) };
    vi.mocked(captureStart).mockImplementation(
      () => new Promise<void>((res) => (release.start = res))
    );

    const starting = translation.capture('patient');
    await vi.waitFor(() => expect(release.start).not.toBeNull());

    await expect(translation.clear()).resolves.toBe(false);
    expect(vi.mocked(clearSession)).not.toHaveBeenCalled();

    release.start!();
    await starting;
    expect(translation.phase).toBe('recording');
  });

  it('expected unusable captures surface as a notice, not an error', async () => {
    const { captureStart, captureStop } = await import('../api/translation');
    vi.mocked(captureStart).mockResolvedValue(undefined);
    vi.mocked(captureStop).mockResolvedValue({
      entry: null,
      note: 'No speech was detected — the microphone picked up silence',
    });

    await translation.capture('patient');
    await translation.capture('patient');

    expect(translation.phase).toBe('idle');
    expect(translation.entries).toHaveLength(0);
    expect(translation.error).toBeNull();
    expect(translation.notice).toContain('No speech was detected');
  });

  it('a pre-upload refusal from remote Cohere reaches the clinician as the same actionable notice', async () => {
    const { captureStart, captureStop } = await import('../api/translation');
    vi.mocked(captureStart).mockResolvedValue(undefined);
    vi.mocked(captureStop).mockResolvedValue({
      entry: null,
      note: 'Cohere cannot transcribe this language. Choose a supported explicit transcription language under Settings → Audio (Auto-detect and Hindi are not available), or switch the remote engine.',
    });

    await translation.capture('patient');
    await translation.capture('patient');

    expect(translation.phase).toBe('idle');
    expect(translation.entries).toHaveLength(0);
    expect(translation.error).toBeNull();
    expect(translation.notice).toContain('Choose a supported explicit transcription language');
  });

  it('notices dismiss themselves after a few seconds and dismissNotice cancels early', async () => {
    vi.useFakeTimers();
    try {
      translation.setNotice('tap too short');
      expect(translation.notice).toBe('tap too short');
      vi.advanceTimersByTime(4100);
      expect(translation.notice).toBeNull();

      translation.setNotice('second notice');
      translation.dismissNotice();
      expect(translation.notice).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it('a forgotten capture auto-stops at the cap', async () => {
    const { captureStop } = await import('../api/translation');
    vi.mocked(captureStop).mockResolvedValue({
      entry: null,
      note: null,
    });

    translation.phase = 'recording';
    translation.activeSpeaker = 'patient';
    translation.elapsed = MAX_UTTERANCE_SECS;

    translation.checkAutoStop();

    expect(vi.mocked(captureStop)).toHaveBeenCalled();
    expect(translation.notice).toContain('stopped automatically');
  });

  it('elapsed derives from wall-clock Date.now() and enforces 120s cap on visibilitychange', async () => {
    vi.useFakeTimers();
    try {
      const { captureStart, captureStop } = await import('../api/translation');
      vi.mocked(captureStart).mockResolvedValue(undefined);
      vi.mocked(captureStop).mockResolvedValue({ entry: null, note: null });

      await translation.capture('patient');
      expect(translation.elapsed).toBe(0);

      // Jump wall-clock forward 125 seconds (simulating background tab timer throttling)
      // and fire visibilitychange — must immediately sync elapsed and auto-stop.
      vi.setSystemTime(Date.now() + 125_000);
      Object.defineProperty(document, 'visibilityState', {
        configurable: true,
        value: 'visible',
      });
      document.dispatchEvent(new Event('visibilitychange'));

      expect(translation.elapsed).toBeGreaterThanOrEqual(125);
      expect(vi.mocked(captureStop)).toHaveBeenCalledTimes(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it('subscribeWaveform epoch fence discards listener if destroy() runs mid-listen', async () => {
    const { captureStart } = await import('../api/translation');
    const unlistenSpy = vi.fn();
    let resolveListen!: (fn: () => void) => void;
    listenMock.mockImplementationOnce(
      () => new Promise((res) => (resolveListen = res))
    );

    const starting = translation.capture('patient');
    await vi.waitFor(() => expect(resolveListen).toBeTypeOf('function'));

    translation.destroy();
    resolveListen(unlistenSpy);
    await starting;

    expect(unlistenSpy).toHaveBeenCalledTimes(1);
    expect(vi.mocked(captureStart)).not.toHaveBeenCalled();
  });

  it('speak calls the api, debounces concurrent clicks, clears prior error on success, and surfaces errors', async () => {
    const { speak } = await import('../api/translation');
    const entry = makeEntry('provider', 'Hello', '你好');
    let releaseSpeak!: () => void;
    vi.mocked(speak).mockImplementationOnce(
      () => new Promise<void>((res) => (releaseSpeak = res))
    );

    translation.error = 'old error';
    const first = translation.speak(entry);
    expect(translation.speaking).toBe(true);
    // Second rapid click is debounced while first is in flight.
    await translation.speak(entry);
    expect(vi.mocked(speak)).toHaveBeenCalledTimes(1);
    expect(vi.mocked(speak)).toHaveBeenCalledWith('你好', 'zh');

    releaseSpeak();
    await first;
    expect(translation.speaking).toBe(false);
    expect(translation.error).toBeNull();

    vi.mocked(speak).mockRejectedValueOnce(
      new Error('No local speech engine found on this Linux system.')
    );
    await translation.speak(entry);
    expect(translation.error).toContain('No local speech engine found');
    expect(translation.speaking).toBe(false);

    // Retrying after a failed speak call is allowed and clears the error on success.
    vi.mocked(speak).mockResolvedValueOnce(undefined);
    await translation.speak(entry);
    expect(translation.error).toBeNull();
    expect(translation.speaking).toBe(false);
  });

  it('exportText returns transcript on success and sets error on failure', async () => {
    const { exportSession } = await import('../api/translation');
    vi.mocked(exportSession).mockResolvedValueOnce('[12:00:00] Provider: Hi');
    translation.error = 'stale error';
    await expect(translation.exportText()).resolves.toBe('[12:00:00] Provider: Hi');
    expect(translation.error).toBeNull();

    vi.mocked(exportSession).mockRejectedValueOnce(new Error('no session'));
    await expect(translation.exportText()).resolves.toBeNull();
    expect(translation.error).toContain('no session');
  });

  it('cancelCapture during startup settles cleanly to idle without stale processing status or leaked listeners', async () => {
    const { captureStart, captureCancel, captureStop } = await import('../api/translation');
    let rejectStart!: (err: unknown) => void;
    vi.mocked(captureStart).mockImplementationOnce(
      () => new Promise<void>((_, rej) => (rejectStart = rej))
    );

    const starting = translation.capture('patient');
    await vi.waitFor(() => expect(rejectStart).toBeTypeOf('function'));
    expect(translation.starting).toBe(true);
    expect(translation.busy).toBe(true);
    expect(translation.phase).toBe('idle');
    expect(listeners.get('waveform-data')).toHaveLength(1);

    const cancelled = await translation.cancelCapture();
    expect(cancelled).toBe(true);
    expect(vi.mocked(captureCancel)).toHaveBeenCalledTimes(1);
    expect(vi.mocked(captureStop)).not.toHaveBeenCalled();

    // Backend rejects captureStart with AppError::Cancelled after cancel completes.
    rejectStart({ kind: 'Cancelled', message: 'Cancelled' });
    await starting;

    expect(translation.phase).toBe('idle');
    expect(translation.activeSpeaker).toBeNull();
    expect(translation.busy).toBe(false);
    expect(translation.starting).toBe(false);
    expect(translation.cancelling).toBe(false);
    expect(translation.captureActive).toBe(false);
    expect(translation.error).toBeNull();
    expect(listeners.get('waveform-data')).toHaveLength(0);
  });

  it('rapid start -> cancel -> start during startup ignores late settlement of first captureStart', async () => {
    const { captureStart, captureCancel } = await import('../api/translation');
    let resolveFirst!: () => void;
    vi.mocked(captureStart)
      .mockImplementationOnce(() => new Promise<void>((res) => (resolveFirst = res)))
      .mockResolvedValueOnce(undefined);

    const first = translation.capture('patient');
    await vi.waitFor(() => expect(resolveFirst).toBeTypeOf('function'));

    await expect(translation.cancelCapture()).resolves.toBe(true);
    expect(vi.mocked(captureCancel)).toHaveBeenCalledTimes(1);
    expect(translation.phase).toBe('idle');
    expect(translation.busy).toBe(false);

    // Immediately start a second capture for the provider.
    await translation.capture('provider');
    expect(translation.phase).toBe('recording');
    expect(translation.activeSpeaker).toBe('provider');
    expect(translation.busy).toBe(false);

    // Now the stale first captureStart resolves late — must NOT clobber the second capture.
    resolveFirst();
    await first;

    expect(translation.phase).toBe('recording');
    expect(translation.activeSpeaker).toBe('provider');
    expect(translation.busy).toBe(false);
    expect(translation.error).toBeNull();
  });

  it('fences stray translation-progress events during startup, recording, and after startup cancel', async () => {
    const { supportedLanguages, getSession, captureStart } = await import('../api/translation');
    vi.mocked(supportedLanguages).mockResolvedValue([]);
    vi.mocked(getSession).mockResolvedValue(null);
    await translation.init();

    let resolveStart!: () => void;
    vi.mocked(captureStart).mockImplementationOnce(
      () => new Promise<void>((res) => (resolveStart = res))
    );

    const starting = translation.capture('patient');
    await vi.waitFor(() => expect(resolveStart).toBeTypeOf('function'));

    // Stray progress events while starting must not flip phase into processing.
    emit('translation-progress', 'transcribing');
    emit('translation-progress', 'translating');
    expect(translation.phase).toBe('idle');

    resolveStart();
    await starting;
    expect(translation.phase).toBe('recording');

    // Stray progress events while recording must NOT wedge phase onto transcribing/translating!
    emit('translation-progress', 'transcribing');
    emit('translation-progress', 'translating');
    expect(translation.phase).toBe('recording');

    await translation.cancelCapture();
    emit('translation-progress', 'transcribing');
    emit('translation-progress', 'translating');
    expect(translation.phase).toBe('idle');
  });

  it('rehydrate racing startup + cancel does not revive a phantom recording status', async () => {
    const { getSession, captureStart } = await import('../api/translation');
    let resolveSession!: (v: import('../api/translation').TranslationSessionInfo | null) => void;
    vi.mocked(getSession).mockImplementationOnce(
      () => new Promise((res) => (resolveSession = res))
    );
    let resolveStart!: () => void;
    vi.mocked(captureStart).mockImplementationOnce(
      () => new Promise<void>((res) => (resolveStart = res))
    );

    const rehydrating = translation.rehydrate();
    await vi.waitFor(() => expect(resolveSession).toBeTypeOf('function'));

    const starting = translation.capture('patient');
    await vi.waitFor(() => expect(resolveStart).toBeTypeOf('function'));
    await translation.cancelCapture();
    resolveStart();
    await starting;

    // Stale getSession snapshot from mid-startup arrives with capture_active: true.
    resolveSession({
      source_lang: 'en',
      target_lang: 'zh',
      history: [],
      mode: 'bidirectional',
      created_at: '2026-09-04T11:00:00Z',
      capture_active: true,
      capture_speaker: 'patient',
      capture_started_at_ms: Date.now(),
    });
    await rehydrating;

    expect(translation.phase).toBe('idle');
    expect(translation.activeSpeaker).toBeNull();
    expect(translation.captureActive).toBe(false);
    expect(listeners.get('waveform-data')).toHaveLength(0);
  });

  it('captureStop failure on OfflineCancelled("cancel") discards retained backend WAV via captureCancel and resets cleanly', async () => {
    const { captureStart, captureStop, captureCancel } = await import('../api/translation');
    vi.mocked(captureStart).mockResolvedValue(undefined);
    vi.mocked(captureStop).mockRejectedValueOnce(new OfflineCancelled('cancel'));

    await translation.capture('patient');
    await translation.capture('patient');

    expect(vi.mocked(captureCancel)).toHaveBeenCalledTimes(1);
    expect(translation.phase).toBe('idle');
    expect(translation.activeSpeaker).toBeNull();
    expect(translation.captureActive).toBe(false);
    expect(translation.pendingRetry).toBe(false);
    expect(translation.pendingRetrySpeaker).toBeNull();
    expect(translation.busy).toBe(false);
    expect(translation.error).toBeNull();
  });

  it('captureStop AiProvider error (missing model/provider) preserves WAV for retry or discard without calling captureCancel', async () => {
    const { captureStart, captureStop, captureCancel } = await import('../api/translation');
    vi.mocked(captureStart).mockResolvedValue(undefined);
    vi.mocked(captureStop).mockRejectedValueOnce({
      kind: 'AiProvider',
      message: 'No AI model configured for translation. Select a model in Settings → Models.',
    });

    await translation.capture('patient');
    await translation.capture('patient');

    expect(vi.mocked(captureCancel)).not.toHaveBeenCalled();
    expect(translation.phase).toBe('idle');
    expect(translation.captureActive).toBe(false);
    expect(translation.pendingRetry).toBe(true);
    expect(translation.pendingRetrySpeaker).toBe('patient');
    expect(translation.error).toContain('No AI model configured');

    // Starting a new capture while pendingRetry is set is blocked until Retry or Discard.
    await translation.capture('provider');
    expect(vi.mocked(captureStart)).toHaveBeenCalledTimes(1);

    // Retry succeeds using the preserved WAV and clears pendingRetry.
    const entry = makeEntry('patient', '你好', 'Hello');
    vi.mocked(captureStop).mockResolvedValueOnce({ entry, note: null });
    await expect(translation.retryPendingUtterance()).resolves.toBe(true);
    expect(translation.pendingRetry).toBe(false);
    expect(translation.pendingRetrySpeaker).toBeNull();
    expect(translation.entries).toEqual([entry]);
    expect(translation.error).toBeNull();
  });

  it('captureStop OfflineCancelled("opened_settings") preserves WAV and allows Discard via captureCancel', async () => {
    const { captureStart, captureStop, captureCancel } = await import('../api/translation');
    vi.mocked(captureStart).mockResolvedValue(undefined);
    vi.mocked(captureStop).mockRejectedValueOnce(new OfflineCancelled('opened_settings'));

    await translation.capture('provider');
    await translation.capture('provider');

    expect(vi.mocked(captureCancel)).not.toHaveBeenCalled();
    expect(translation.phase).toBe('idle');
    expect(translation.captureActive).toBe(false);
    expect(translation.pendingRetry).toBe(true);
    expect(translation.pendingRetrySpeaker).toBe('provider');
    expect(translation.error).toBeNull();
    expect(translation.notice).toContain('Retry translation');

    // Explicit Discard calls captureCancel and clears pendingRetry.
    await expect(translation.discardPendingUtterance()).resolves.toBe(true);
    expect(vi.mocked(captureCancel)).toHaveBeenCalledTimes(1);
    expect(translation.pendingRetry).toBe(false);
    expect(translation.pendingRetrySpeaker).toBeNull();
    expect(translation.notice).toBeNull();
  });

  it('rehydrate restores pending_retry state instead of fake recording', async () => {
    const { getSession } = await import('../api/translation');
    vi.mocked(getSession).mockResolvedValueOnce({
      source_lang: 'en',
      target_lang: 'zh',
      history: [],
      mode: 'bidirectional',
      created_at: '2026-09-04T11:00:00Z',
      capture_active: false,
      pending_retry: true,
      pending_retry_speaker: 'patient',
    });

    await translation.rehydrate();

    expect(translation.phase).toBe('idle');
    expect(translation.captureActive).toBe(false);
    expect(translation.pendingRetry).toBe(true);
    expect(translation.pendingRetrySpeaker).toBe('patient');
    expect(listeners.get('waveform-data') ?? []).toHaveLength(0);
  });

  it('Race 3A: stale captureStart resolving while cancelCapture is still in flight does not fire a second captureCancel', async () => {
    const { captureStart, captureCancel } = await import('../api/translation');
    let resolveFirstStart!: () => void;
    let resolveCancel!: () => void;
    vi.mocked(captureStart)
      .mockImplementationOnce(() => new Promise<void>((res) => (resolveFirstStart = res)))
      .mockResolvedValueOnce(undefined);
    vi.mocked(captureCancel).mockImplementationOnce(
      () => new Promise<void>((res) => (resolveCancel = res))
    );

    const first = translation.capture('patient');
    await vi.waitFor(() => expect(resolveFirstStart).toBeTypeOf('function'));

    // Start cancelCapture (holds _cancelling = true, _busy = true while awaiting captureCancel).
    const cancelling = translation.cancelCapture();
    await vi.waitFor(() => expect(resolveCancel).toBeTypeOf('function'));
    expect(translation.cancelling).toBe(true);
    expect(translation.busy).toBe(true);

    // Stale captureStart resolves while cancelCapture is STILL pending!
    resolveFirstStart();
    await first;

    // Must NOT have fired a second captureCancel.
    expect(vi.mocked(captureCancel)).toHaveBeenCalledTimes(1);

    // Finish the first cancelCapture, then start a new capture — must succeed untouched.
    resolveCancel();
    await expect(cancelling).resolves.toBe(true);
    await translation.capture('provider');
    expect(translation.phase).toBe('recording');
    expect(translation.activeSpeaker).toBe('provider');
    expect(vi.mocked(captureCancel)).toHaveBeenCalledTimes(1);
  });

  it('Race 3B: defensive captureCancel holds busy/cancelling/captureActive until teardown settles and blocks concurrent capture', async () => {
    const { captureStart, captureCancel } = await import('../api/translation');
    let resolveStart!: () => void;
    let resolveDefensiveCancel!: () => void;
    vi.mocked(captureStart)
      .mockImplementationOnce(() => new Promise<void>((res) => (resolveStart = res)))
      .mockResolvedValueOnce(undefined);
    vi.mocked(captureCancel)
      .mockResolvedValueOnce(undefined)
      .mockImplementationOnce(
        () => new Promise<void>((res) => (resolveDefensiveCancel = res))
      );

    const starting = translation.capture('patient');
    await vi.waitFor(() => expect(resolveStart).toBeTypeOf('function'));

    // Out-of-order cancel completes before captureStart returns.
    await expect(translation.cancelCapture()).resolves.toBe(true);
    expect(vi.mocked(captureCancel)).toHaveBeenCalledTimes(1);

    // Stale captureStart resolves Ok -> triggers tracked defensive captureCancel.
    resolveStart();
    await vi.waitFor(() => expect(resolveDefensiveCancel).toBeTypeOf('function'));

    expect(translation.busy).toBe(true);
    expect(translation.cancelling).toBe(true);
    expect(translation.captureActive).toBe(true);

    // Concurrent capture attempt during defensive teardown MUST be blocked.
    await translation.capture('provider');
    expect(vi.mocked(captureStart)).toHaveBeenCalledTimes(1);

    // Once defensive teardown resolves, store unlocks cleanly.
    resolveDefensiveCancel();
    await starting;
    expect(vi.mocked(captureCancel)).toHaveBeenCalledTimes(2);
    expect(translation.phase).toBe('idle');
    expect(translation.activeSpeaker).toBeNull();
    expect(translation.captureActive).toBe(false);
    expect(translation.cancelling).toBe(false);
    expect(translation.busy).toBe(false);
    expect(translation.error).toBeNull();
    expect(listeners.get('waveform-data')).toHaveLength(0);
  });

  it('rehydrate fenced by sessionEpoch does not resurrect cleared entries or clobber restarted session', async () => {
    const { getSession, clearSession, startSession } = await import('../api/translation');
    const staleEntry = makeEntry('patient', 'Sensitive PHI', 'Translated PHI');

    // Case 1: rehydrate racing clear().
    let resolveSession1!: (v: import('../api/translation').TranslationSessionInfo | null) => void;
    vi.mocked(getSession).mockImplementationOnce(
      () => new Promise((res) => (resolveSession1 = res))
    );
    vi.mocked(clearSession).mockResolvedValueOnce(undefined);

    translation.entries = [staleEntry];
    const rehydrating1 = translation.rehydrate();
    await vi.waitFor(() => expect(resolveSession1).toBeTypeOf('function'));

    await expect(translation.clear()).resolves.toBe(true);
    expect(translation.entries).toEqual([]);

    resolveSession1({
      source_lang: 'en',
      target_lang: 'zh',
      history: [staleEntry],
      mode: 'bidirectional',
      created_at: '2026-09-04T11:00:00Z',
    });
    await rehydrating1;

    // Stale snapshot must NOT resurrect cleared PHI entries or sessionActive!
    expect(translation.entries).toEqual([]);

    // Case 2: rehydrate racing restartSession().
    let resolveSession2!: (v: import('../api/translation').TranslationSessionInfo | null) => void;
    vi.mocked(getSession).mockImplementationOnce(
      () => new Promise((res) => (resolveSession2 = res))
    );
    vi.mocked(startSession).mockResolvedValueOnce({
      source_lang: 'en',
      target_lang: 'fr',
      history: [],
      mode: 'bidirectional',
      created_at: '2026-09-04T12:00:00Z',
    });

    const rehydrating2 = translation.rehydrate();
    await vi.waitFor(() => expect(resolveSession2).toBeTypeOf('function'));

    await expect(translation.restartSession('en', 'fr')).resolves.toBe(true);
    expect(translation.patientLang).toBe('fr');

    resolveSession2({
      source_lang: 'en',
      target_lang: 'zh',
      history: [staleEntry],
      mode: 'bidirectional',
      created_at: '2026-09-04T11:00:00Z',
    });
    await rehydrating2;

    expect(translation.patientLang).toBe('fr');
    expect(translation.entries).toEqual([]);
  });

  it('destroy mid-ensureSession does not leave sessionActive stale', async () => {
    const { startSession, captureStart } = await import('../api/translation');
    let resolveSession!: (v: import('../api/translation').TranslationSessionInfo) => void;
    vi.mocked(startSession)
      .mockImplementationOnce(() => new Promise((res) => (resolveSession = res)))
      .mockResolvedValueOnce({
        source_lang: 'en',
        target_lang: 'zh',
        history: [],
        mode: 'bidirectional',
        created_at: '2026-09-04T11:00:00Z',
      });
    vi.mocked(captureStart).mockResolvedValue(undefined);

    const first = translation.capture('patient');
    await vi.waitFor(() => expect(resolveSession).toBeTypeOf('function'));

    // Destroy while startSession is still pending.
    translation.destroy();
    resolveSession({
      source_lang: 'en',
      target_lang: 'zh',
      history: [],
      mode: 'bidirectional',
      created_at: '2026-09-04T11:00:00Z',
    });
    await first;

    // A fresh session after destroy must still invoke startSession (not skip via stale sessionActive).
    translation.providerLang = 'en';
    translation.patientLang = 'zh';
    await translation.capture('patient');
    expect(vi.mocked(startSession)).toHaveBeenCalledTimes(2);
    expect(translation.phase).toBe('recording');
  });
});
