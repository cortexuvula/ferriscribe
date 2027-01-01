// @vitest-environment jsdom
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor } from '@testing-library/svelte';

const h = vi.hoisted(() => ({
  settingsState: {
    translation_provider_language: 'en',
    translation_patient_language: 'es',
    stt_mode: 'local' as 'local' | 'remote',
    local_stt_engine: 'whisper' as 'whisper' | 'cohere',
    stt_remote_engine: null as 'whisper' | 'cohere' | null,
  },
  settingsSave: vi.fn(async () => {}),
  audioState: {
    state: 'idle' as 'idle' | 'recording' | 'paused' | 'stopped',
  },
  audioBusy: false,
  copyToClipboard: vi.fn(async () => {}),
  toastSuccess: vi.fn(),
  toastError: vi.fn(),
  supportedLanguages: vi.fn(),
  startSession: vi.fn(),
  getSession: vi.fn(),
  clearSession: vi.fn(),
  exportSession: vi.fn(),
  captureStart: vi.fn(),
  captureStop: vi.fn(),
  captureCancel: vi.fn(),
  textUtterance: vi.fn(),
  speak: vi.fn(),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(async () => () => {}),
}));

vi.mock('../api/translation', () => ({
  supportedLanguages: h.supportedLanguages,
  startSession: h.startSession,
  getSession: h.getSession,
  clearSession: h.clearSession,
  exportSession: h.exportSession,
  captureStart: h.captureStart,
  captureStop: h.captureStop,
  captureCancel: h.captureCancel,
  textUtterance: h.textUtterance,
  speak: h.speak,
}));

vi.mock('../stores/settings.svelte', () => ({
  settings: {
    get state() {
      return h.settingsState;
    },
    save: h.settingsSave,
  },
}));

vi.mock('../stores/audio.svelte', () => ({
  audio: {
    get state() {
      return h.audioState;
    },
    get busy() {
      return h.audioBusy;
    },
  },
}));

vi.mock('../utils/clipboard', () => ({
  copyToClipboard: h.copyToClipboard,
}));

vi.mock('../stores/toasts.svelte', () => ({
  toasts: {
    success: h.toastSuccess,
    error: h.toastError,
  },
}));

import TranslateTab from './TranslateTab.svelte';
import { translation } from '../stores/translation.svelte';
import { remoteStt } from '../stores/remoteStt.svelte';
import { pushOverlay } from '../stores/overlay';

const LANGS = [
  { code: 'en', name: 'English' },
  { code: 'es', name: 'Spanish' },
  { code: 'fr', name: 'French' },
  { code: 'ar', name: 'Arabic (العربية)' },
  { code: 'hi', name: 'Hindi (हिन्दी)' },
  { code: 'ru', name: 'Russian (Русский)' },
];

function makeEntry(
  speaker: 'provider' | 'patient',
  original: string,
  translated: string,
  source_lang = 'en',
  target_lang = 'es'
) {
  return {
    original,
    translated,
    source_lang,
    target_lang,
    timestamp: '2026-09-04T12:00:00Z',
    speaker,
  };
}

beforeEach(() => {
  vi.clearAllMocks();
  translation.destroy();
  translation.languages = [];
  remoteStt.effectiveEngine = '';
  h.settingsState = {
    translation_provider_language: 'en',
    translation_patient_language: 'es',
    stt_mode: 'local',
    local_stt_engine: 'whisper',
    stt_remote_engine: null,
  };
  h.audioState = { state: 'idle' };
  h.audioBusy = false;
  h.supportedLanguages.mockResolvedValue(LANGS);
  h.getSession.mockResolvedValue(null);
  h.startSession.mockResolvedValue({
    source_lang: 'en',
    target_lang: 'es',
    history: [],
    mode: 'bidirectional',
    created_at: '2026-09-04T12:00:00Z',
  });
  h.clearSession.mockResolvedValue(undefined);
  h.captureStart.mockResolvedValue(undefined);
  h.captureCancel.mockResolvedValue(undefined);
  h.speak.mockResolvedValue(undefined);
});

afterEach(() => {
  cleanup();
  translation.destroy();
});

describe('TranslateTab', () => {
  it('seeds languages from settings, renders defensive fallback option for unknown codes, and shows language names on talk buttons', async () => {
    h.settingsState.translation_provider_language = 'nl';
    h.settingsState.translation_patient_language = 'es';

    render(TranslateTab);
    await waitFor(() => expect(h.supportedLanguages).toHaveBeenCalled());

    const physicianSelect = screen.getByLabelText('Physician') as HTMLSelectElement;
    expect(physicianSelect.value).toBe('nl');
    expect(Array.from(physicianSelect.options).some((o) => o.value === 'nl')).toBe(true);

    expect(screen.getByRole('button', { name: /Patient \(Spanish\)/i })).toBeTruthy();
    expect(screen.getByRole('button', { name: /Physician \(nl\)/i })).toBeTruthy();
  });

  it('immediately reverts equal-language selection without corrupting the store', async () => {
    render(TranslateTab);
    await waitFor(() => expect(translation.languages.length).toBeGreaterThan(0));

    const patientSelect = screen.getByLabelText('Patient') as HTMLSelectElement;
    expect(patientSelect.value).toBe('es');

    await fireEvent.change(patientSelect, { target: { value: 'en' } });

    expect(translation.patientLang).toBe('es');
    expect(patientSelect.value).toBe('es');
    expect(screen.getByRole('status').textContent).toContain('must differ');
    expect(h.startSession).not.toHaveBeenCalled();
  });

  it('confirms language change when history exists, reverts on cancel/unmount without corrupting store, and clears typedInput on confirm', async () => {
    h.getSession.mockResolvedValue({
      source_lang: 'en',
      target_lang: 'es',
      history: [makeEntry('provider', 'Hello', 'Hola')],
      mode: 'bidirectional',
      created_at: '2026-09-04T12:00:00Z',
    });

    const view = render(TranslateTab);
    await waitFor(() => expect(translation.entries).toHaveLength(1));

    const input = screen.getByLabelText('Type what was said') as HTMLInputElement;
    await fireEvent.input(input, { target: { value: 'Patient PHI note' } });

    const patientSelect = screen.getByLabelText('Patient') as HTMLSelectElement;
    await fireEvent.change(patientSelect, { target: { value: 'fr' } });

    // Confirm dialog is open, and singleton store is STILL 'es' (not corrupted).
    expect(await screen.findByRole('alertdialog')).toBeTruthy();
    expect(translation.patientLang).toBe('es');

    // Cancel snaps select back to 'es'.
    await fireEvent.click(screen.getByRole('button', { name: 'Keep current' }));
    expect(patientSelect.value).toBe('es');
    expect(translation.patientLang).toBe('es');

    // Open confirm again and unmount mid-dialog — singleton store must remain 'es'.
    await fireEvent.change(patientSelect, { target: { value: 'fr' } });
    expect(await screen.findByRole('alertdialog')).toBeTruthy();
    view.unmount();
    expect(translation.patientLang).toBe('es');

    // Remount and confirm the language change — restarts session FIRST, clears typedInput, saves settings.
    render(TranslateTab);
    await waitFor(() => expect(translation.entries).toHaveLength(1));
    const input2 = screen.getByLabelText('Type what was said') as HTMLInputElement;
    await fireEvent.input(input2, { target: { value: 'Unsent PHI' } });
    await fireEvent.change(screen.getByLabelText('Patient'), { target: { value: 'fr' } });
    await fireEvent.click(await screen.findByRole('button', { name: 'Change languages' }));

    await waitFor(() => expect(h.startSession).toHaveBeenCalledWith('fr', 'en'));
    expect(h.settingsSave).toHaveBeenCalledWith(
      expect.objectContaining({
        translation_provider_language: 'en',
        translation_patient_language: 'fr',
      })
    );
    expect(input2.value).toBe('');
  });

  it('reverts selects and skips settings.save when restartSession fails', async () => {
    h.startSession.mockRejectedValueOnce(new Error('backend locked'));
    render(TranslateTab);
    await waitFor(() => expect(translation.languages.length).toBeGreaterThan(0));

    const patientSelect = screen.getByLabelText('Patient') as HTMLSelectElement;
    await fireEvent.change(patientSelect, { target: { value: 'fr' } });

    await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('backend locked'));
    expect(patientSelect.value).toBe('es');
    expect(translation.patientLang).toBe('es');
    expect(h.settingsSave).not.toHaveBeenCalled();
  });

  it('swap button swaps physician and patient languages when idle', async () => {
    render(TranslateTab);
    await waitFor(() => expect(translation.languages.length).toBeGreaterThan(0));

    const swapBtn = screen.getByRole('button', { name: /Swap physician and patient languages/i });
    await fireEvent.click(swapBtn);

    await waitFor(() => expect(h.startSession).toHaveBeenCalledWith('en', 'es'));
  });

  it('disables BOTH talk buttons, selects, typed input, and Clear during transcribing/translating (no active-button glitch)', async () => {
    let releaseStop!: (v: { entry: ReturnType<typeof makeEntry> | null; note: string | null }) => void;
    h.captureStop.mockImplementationOnce(
      () => new Promise((res) => (releaseStop = res))
    );

    render(TranslateTab);
    await waitFor(() => expect(translation.languages.length).toBeGreaterThan(0));

    const patientBtn = screen.getByRole('button', { name: /Patient \(Spanish\)/i }) as HTMLButtonElement;
    const providerBtn = screen.getByRole('button', { name: /Physician \(English\)/i }) as HTMLButtonElement;

    // Start recording as patient: Stop + Cancel enabled, Physician + selects + typed input disabled.
    await fireEvent.click(patientBtn);
    await waitFor(() => expect(translation.phase).toBe('recording'));
    expect(patientBtn.disabled).toBe(false);
    expect(patientBtn.getAttribute('aria-pressed')).toBe('true');
    expect(providerBtn.disabled).toBe(true);
    expect(screen.getByRole('button', { name: /Cancel/i })).toBeTruthy();
    expect(document.body.textContent).toContain('0:00 / 2:00');
    expect(document.body.textContent).toContain('Listening — Patient');

    // Stop recording -> enters 'transcribing' while activeSpeaker is still 'patient'.
    // BOTH talk buttons must now be disabled!
    await fireEvent.click(patientBtn);
    await waitFor(() => expect(translation.phase).toBe('transcribing'));
    expect(patientBtn.disabled).toBe(true);
    expect(providerBtn.disabled).toBe(true);
    expect((screen.getByLabelText('Physician') as HTMLSelectElement).disabled).toBe(true);
    expect((screen.getByLabelText('Type what was said') as HTMLInputElement).disabled).toBe(true);
    expect((screen.getByRole('button', { name: 'Clear' }) as HTMLButtonElement).disabled).toBe(true);

    releaseStop({ entry: makeEntry('patient', 'Hola', 'Hello', 'es', 'en'), note: null });
    await waitFor(() => expect(translation.phase).toBe('idle'));
  });

  it('preserves typedInput on failure, clears it on success, and disables patient speaker toggle when patientLang is unset', async () => {
    h.settingsState.translation_patient_language = '';
    render(TranslateTab);
    await waitFor(() => expect(translation.languages.length).toBeGreaterThan(0));

    const toggleGroup = screen.getByRole('group', { name: 'Typed text speaker' });
    const toggleButtons = toggleGroup.querySelectorAll('button');
    expect(toggleButtons[0].getAttribute('aria-pressed')).toBe('true');
    expect(toggleButtons[1].disabled).toBe(true);

    // Pick patient language so we can test typed submission.
    await fireEvent.change(screen.getByLabelText('Patient'), { target: { value: 'es' } });
    await waitFor(() => expect(toggleButtons[1].disabled).toBe(false));

    const input = screen.getByLabelText('Type what was said') as HTMLInputElement;
    await fireEvent.input(input, { target: { value: 'Take one tablet' } });

    // Failure preserves typed text.
    h.textUtterance.mockRejectedValueOnce(new Error('timeout'));
    await fireEvent.keyDown(input, { key: 'Enter' });
    await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('timeout'));
    expect(input.value).toBe('Take one tablet');

    // Shift+Enter does not submit.
    await fireEvent.keyDown(input, { key: 'Enter', shiftKey: true });
    expect(h.textUtterance).toHaveBeenCalledTimes(1);

    // Success clears typed text.
    h.textUtterance.mockResolvedValueOnce(makeEntry('provider', 'Take one tablet', 'Tome una tableta'));
    await fireEvent.click(screen.getByRole('button', { name: 'Translate' }));
    await waitFor(() => expect(translation.entries).toHaveLength(1));
    await waitFor(() => expect(input.value).toBe(''));
  });

  it('prioritizes error banner over notice banner and renders accessible error dismiss button', async () => {
    render(TranslateTab);
    await waitFor(() => expect(translation.languages.length).toBeGreaterThan(0));

    translation.setNotice('Soft notice');
    translation.error = 'Critical translation failure';

    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('Critical translation failure');
    expect(screen.queryByText('Soft notice')).toBeNull();

    await fireEvent.click(screen.getByRole('button', { name: 'Dismiss error' }));
    expect(translation.error).toBeNull();
    expect(screen.getByRole('status').textContent).toContain('Soft notice');
  });

  it('shows upfront Cohere STT warning for Hindi/Russian and hides it for supported languages', async () => {
    h.settingsState.stt_mode = 'local';
    h.settingsState.local_stt_engine = 'cohere';
    h.settingsState.translation_patient_language = 'hi';

    render(TranslateTab);
    await waitFor(() => expect(translation.languages.length).toBeGreaterThan(0));

    expect(screen.getByRole('status').textContent).toContain('Cohere Transcribe cannot capture speech');
    expect(screen.getByRole('status').textContent).toContain('Hindi');

    await fireEvent.change(screen.getByLabelText('Patient'), { target: { value: 'es' } });
    await waitFor(() =>
      expect(screen.queryByText(/Cohere Transcribe cannot capture speech/i)).toBeNull()
    );
  });

  it('renders dir="auto" and lang attributes on utterances (RTL Arabic) and disables TTS while recording', async () => {
    h.getSession.mockResolvedValue({
      source_lang: 'en',
      target_lang: 'ar',
      history: [
        makeEntry('provider', 'Take 500 mg daily.', 'تناول 500 ملغ يومياً.', 'en', 'ar'),
      ],
      mode: 'bidirectional',
      created_at: '2026-09-04T12:00:00Z',
    });

    const { container } = render(TranslateTab);
    await waitFor(() => expect(translation.entries).toHaveLength(1));

    const messagesArea = container.querySelector('.messages-area')!;
    expect(messagesArea.getAttribute('aria-live')).toBe('polite');

    const orig = container.querySelector('.original')!;
    const trans = container.querySelector('.translated')!;
    expect(orig.getAttribute('dir')).toBe('auto');
    expect(orig.getAttribute('lang')).toBe('en');
    expect(trans.getAttribute('dir')).toBe('auto');
    expect(trans.getAttribute('lang')).toBe('ar');

    // TTS button disabled during live capture to prevent acoustic feedback.
    const speakBtn = screen.getByRole('button', { name: /Read Arabic/i }) as HTMLButtonElement;
    expect(speakBtn.disabled).toBe(false);

    await fireEvent.click(screen.getByRole('button', { name: /Physician \(English\)/i }));
    await waitFor(() => expect(translation.phase).toBe('recording'));
    expect(speakBtn.disabled).toBe(true);

    // Cancel capture via Escape keyboard shortcut.
    await fireEvent.keyDown(window, { key: 'Escape' });
    await waitFor(() => expect(h.captureCancel).toHaveBeenCalledTimes(1));
    expect(translation.phase).toBe('idle');
  });

  it('stands down keyboard shortcuts when an overlay is open and clears typedInput on Clear confirm', async () => {
    h.getSession.mockResolvedValue({
      source_lang: 'en',
      target_lang: 'es',
      history: [makeEntry('provider', 'Hi', 'Hola')],
      mode: 'bidirectional',
      created_at: '2026-09-04T12:00:00Z',
    });

    render(TranslateTab);
    await waitFor(() => expect(translation.entries).toHaveLength(1));

    const overlayEl = document.createElement('div');
    const pop = pushOverlay(overlayEl);
    try {
      await fireEvent.keyDown(window, { altKey: true, code: 'Digit1' });
      expect(h.captureStart).not.toHaveBeenCalled();
    } finally {
      pop();
    }

    const input = screen.getByLabelText('Type what was said') as HTMLInputElement;
    await fireEvent.input(input, { target: { value: 'Draft PHI' } });

    await fireEvent.click(screen.getByRole('button', { name: 'Clear' }));
    const dialog = await screen.findByRole('alertdialog');
    expect(dialog.textContent).toContain('cannot be undone');
    const confirmBtns = screen.getAllByRole('button', { name: 'Clear' });
    await fireEvent.click(confirmBtns[confirmBtns.length - 1]);

    await waitFor(() => expect(h.clearSession).toHaveBeenCalledTimes(1));
    expect(input.value).toBe('');
  });

  it('copies transcript to clipboard and toasts success or failure', async () => {
    h.getSession.mockResolvedValue({
      source_lang: 'en',
      target_lang: 'es',
      history: [makeEntry('provider', 'Hi', 'Hola')],
      mode: 'bidirectional',
      created_at: '2026-09-04T12:00:00Z',
    });
    h.exportSession.mockResolvedValue('[12:00:00] Provider: Hi');

    render(TranslateTab);
    await waitFor(() => expect(translation.entries).toHaveLength(1));

    await fireEvent.click(screen.getByRole('button', { name: 'Copy transcript' }));
    await waitFor(() => expect(h.copyToClipboard).toHaveBeenCalledWith('[12:00:00] Provider: Hi'));
    expect(h.toastSuccess).toHaveBeenCalled();

    h.copyToClipboard.mockRejectedValueOnce(new Error('clipboard denied'));
    await fireEvent.click(screen.getByRole('button', { name: 'Copy transcript' }));
    await waitFor(() => expect(h.toastError).toHaveBeenCalled());
  });

  it('renders the welcome read-aloud hint and clickable speaker button on Linux userAgents', async () => {
    const uaSpy = vi
      .spyOn(window.navigator, 'userAgent', 'get')
      .mockReturnValue('Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15');
    try {
      const welcomeView = render(TranslateTab);
      await waitFor(() => expect(h.supportedLanguages).toHaveBeenCalled());
      expect(document.body.textContent).toContain('(or hear, with 🔊)');
      welcomeView.unmount();

      translation.destroy();
      h.getSession.mockResolvedValueOnce({
        source_lang: 'en',
        target_lang: 'es',
        history: [makeEntry('provider', 'Take two tablets', 'Tome dos tabletas', 'en', 'es')],
        mode: 'bidirectional',
        created_at: '2026-09-04T12:00:00Z',
      });

      render(TranslateTab);
      await waitFor(() => expect(translation.entries).toHaveLength(1));

      const speakBtn = screen.getByRole('button', {
        name: /Read Spanish translation aloud/i,
      }) as HTMLButtonElement;
      expect(speakBtn.disabled).toBe(false);

      await fireEvent.click(speakBtn);
      await waitFor(() => expect(h.speak).toHaveBeenCalledWith('Tome dos tabletas', 'es'));
    } finally {
      uaSpy.mockRestore();
    }
  });

  it('shows actionable missing-engine TTS error in error banner and re-enables speaker button for retry', async () => {
    const missingEngineMsg =
      'TTS provider error: No local speech engine found on this Linux system. ' +
      'Install espeak-ng or speech-dispatcher (e.g. sudo apt install espeak-ng) to enable read-aloud.';
    h.getSession.mockResolvedValue({
      source_lang: 'en',
      target_lang: 'es',
      history: [makeEntry('provider', 'Hello', 'Hola', 'en', 'es')],
      mode: 'bidirectional',
      created_at: '2026-09-04T12:00:00Z',
    });
    h.speak.mockRejectedValueOnce({
      kind: 'TtsProvider',
      message: missingEngineMsg,
    });

    render(TranslateTab);
    await waitFor(() => expect(translation.entries).toHaveLength(1));

    const speakBtn = screen.getByRole('button', {
      name: /Read Spanish translation aloud/i,
    }) as HTMLButtonElement;

    await fireEvent.click(speakBtn);

    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain(missingEngineMsg);
    expect(speakBtn.disabled).toBe(false);
    expect(translation.speaking).toBe(false);

    // Retry after installing an engine succeeds and clears the error banner.
    h.speak.mockResolvedValueOnce(undefined);
    await fireEvent.click(speakBtn);
    await waitFor(() => expect(h.speak).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(screen.queryByRole('alert')).toBeNull());
    expect(speakBtn.disabled).toBe(false);
  });

  it('cancelling during capture startup via Cancel button or Escape returns cleanly to idle with no processing status', async () => {
    let rejectStart!: (err: unknown) => void;
    h.captureStart.mockImplementationOnce(
      () => new Promise<void>((_, rej) => (rejectStart = rej))
    );

    render(TranslateTab);
    await waitFor(() => expect(translation.languages.length).toBeGreaterThan(0));

    const patientBtn = screen.getByRole('button', {
      name: /Patient \(Spanish\)/i,
    }) as HTMLButtonElement;
    await fireEvent.click(patientBtn);
    await waitFor(() => expect(rejectStart).toBeTypeOf('function'));

    // Cancel button is visible and enabled while startup is pending.
    const cancelBtn = screen.getByRole('button', { name: /Cancel/i }) as HTMLButtonElement;
    expect(cancelBtn.disabled).toBe(false);

    await fireEvent.click(cancelBtn);
    rejectStart({ kind: 'Cancelled', message: 'Cancelled' });

    await waitFor(() => expect(h.captureCancel).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(translation.busy).toBe(false));

    expect(translation.phase).toBe('idle');
    expect(translation.activeSpeaker).toBeNull();
    expect(document.body.textContent).not.toContain('Processing');
    expect(document.body.textContent).not.toContain('Transcribing…');
    expect(document.body.textContent).not.toContain('Translating…');
    expect(document.body.textContent).not.toContain('Listening —');
    expect(screen.queryByRole('alert')).toBeNull();
    expect(patientBtn.disabled).toBe(false);

    // Also verify Escape cancels startup cleanly.
    let rejectStart2!: (err: unknown) => void;
    h.captureStart.mockImplementationOnce(
      () => new Promise<void>((_, rej) => (rejectStart2 = rej))
    );
    await fireEvent.click(patientBtn);
    await waitFor(() => expect(rejectStart2).toBeTypeOf('function'));

    await fireEvent.keyDown(window, { key: 'Escape' });
    rejectStart2({ kind: 'Cancelled', message: 'Cancelled' });

    await waitFor(() => expect(h.captureCancel).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(translation.busy).toBe(false));
    expect(translation.phase).toBe('idle');
    expect(screen.queryByRole('alert')).toBeNull();
    expect(patientBtn.disabled).toBe(false);
  });

  it('shows Retry/Discard banner on AiProvider error and OfflineCancelled("opened_settings"), disables Talk buttons, and supports Retry & Discard', async () => {
    const { OfflineCancelled } = await import('../api/invokeWithOfflineHandling');
    render(TranslateTab);
    await waitFor(() => expect(translation.languages.length).toBeGreaterThan(0));

    const patientBtn = screen.getByRole('button', {
      name: /Patient \(Spanish\)/i,
    }) as HTMLButtonElement;
    const providerBtn = screen.getByRole('button', {
      name: /Physician \(English\)/i,
    }) as HTMLButtonElement;

    // 1. AiProvider missing-model error preserves WAV and renders Retry/Discard + error banner.
    h.captureStop.mockRejectedValueOnce({
      kind: 'AiProvider',
      message: 'No AI model configured for translation. Select a model in Settings → Models.',
    });
    await fireEvent.click(patientBtn);
    await waitFor(() => expect(translation.phase).toBe('recording'));
    await fireEvent.click(patientBtn);

    await waitFor(() => expect(translation.pendingRetry).toBe(true));
    expect(h.captureCancel).not.toHaveBeenCalled();
    expect(screen.getByRole('alert').textContent).toContain('No AI model configured');
    expect(screen.getByRole('button', { name: 'Retry translation' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Discard recording' })).toBeTruthy();
    expect(patientBtn.disabled).toBe(true);
    expect(providerBtn.disabled).toBe(true);

    // Retry succeeds and clears the banner + re-enables Talk buttons.
    h.captureStop.mockResolvedValueOnce({
      entry: makeEntry('patient', 'Hola', 'Hello', 'es', 'en'),
      note: null,
    });
    await fireEvent.click(screen.getByRole('button', { name: 'Retry translation' }));
    await waitFor(() => expect(translation.entries).toHaveLength(1));
    expect(translation.pendingRetry).toBe(false);
    expect(screen.queryByRole('button', { name: 'Retry translation' })).toBeNull();
    expect(patientBtn.disabled).toBe(false);

    // 2. OfflineCancelled('opened_settings') preserves WAV and lets Discard shred it.
    h.captureStop.mockRejectedValueOnce(new OfflineCancelled('opened_settings'));
    await fireEvent.click(providerBtn);
    await waitFor(() => expect(translation.phase).toBe('recording'));
    await fireEvent.click(providerBtn);

    await waitFor(() => expect(translation.pendingRetry).toBe(true));
    expect(h.captureCancel).not.toHaveBeenCalled();
    expect(screen.getByRole('status').textContent).toContain('Retry translation');
    await fireEvent.click(screen.getByRole('button', { name: 'Discard recording' }));
    await waitFor(() => expect(h.captureCancel).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(translation.pendingRetry).toBe(false));
    expect(providerBtn.disabled).toBe(false);
  });

  it('rehydrate with pending_retry renders Retry/Discard banner without fake recording state', async () => {
    h.getSession.mockResolvedValueOnce({
      source_lang: 'en',
      target_lang: 'es',
      history: [],
      mode: 'bidirectional',
      created_at: '2026-09-04T12:00:00Z',
      capture_active: false,
      pending_retry: true,
      pending_retry_speaker: 'patient',
    });

    render(TranslateTab);
    await waitFor(() => expect(translation.pendingRetry).toBe(true));

    expect(translation.phase).toBe('idle');
    expect(document.body.textContent).not.toContain('Listening —');
    expect(screen.getByRole('button', { name: 'Retry translation' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Discard recording' })).toBeTruthy();
  });

  it('disables speak-aloud button during capture startup and shows disabled "Cancelling…" while cancelCapture is pending', async () => {
    h.getSession.mockResolvedValueOnce({
      source_lang: 'en',
      target_lang: 'es',
      history: [makeEntry('provider', 'Hello', 'Hola', 'en', 'es')],
      mode: 'bidirectional',
      created_at: '2026-09-04T12:00:00Z',
    });

    let rejectStart!: (err: unknown) => void;
    let resolveCancel!: () => void;
    h.captureStart.mockImplementationOnce(
      () => new Promise<void>((_, rej) => (rejectStart = rej))
    );
    h.captureCancel.mockImplementationOnce(
      () => new Promise<void>((res) => (resolveCancel = res))
    );

    render(TranslateTab);
    await waitFor(() => expect(translation.entries).toHaveLength(1));

    const speakBtn = screen.getByRole('button', {
      name: /Read Spanish translation aloud/i,
    }) as HTMLButtonElement;
    expect(speakBtn.disabled).toBe(false);

    // Click Patient talk button -> enters starting (phase is still 'idle', captureActive is true).
    await fireEvent.click(screen.getByRole('button', { name: /Patient \(Spanish\)/i }));
    await waitFor(() => expect(rejectStart).toBeTypeOf('function'));
    expect(translation.starting).toBe(true);
    expect(translation.phase).toBe('idle');
    expect(speakBtn.disabled).toBe(true);

    // Click Cancel -> button stays mounted displaying "Cancelling…" (disabled) while captureCancel is pending.
    await fireEvent.click(screen.getByRole('button', { name: /Cancel/i }));
    await waitFor(() => expect(resolveCancel).toBeTypeOf('function'));
    const cancellingBtn = screen.getByRole('button', {
      name: 'Cancelling…',
    }) as HTMLButtonElement;
    expect(cancellingBtn.disabled).toBe(true);
    expect(speakBtn.disabled).toBe(true);

    // Complete cancel and reject stale start -> returns cleanly to idle and re-enables speak button.
    resolveCancel();
    rejectStart({ kind: 'Cancelled', message: 'Cancelled' });
    await waitFor(() => expect(translation.busy).toBe(false));
    expect(screen.queryByRole('button', { name: 'Cancelling…' })).toBeNull();
    expect(speakBtn.disabled).toBe(false);
  });
});
