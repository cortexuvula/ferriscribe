// @vitest-environment jsdom
/**
 * Regression tests for P1-40:
 * Rust `AppResult<T>` commands reject with structured `{ kind, message }`
 * `AppError` objects (not `Error` instances). Verify that update surfaces
 * (`UpdateBanner`, `About`) and settings/onboarding/store catch blocks extract
 * `message` via `formatError(e)` and never render `[object Object]`.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor } from '@testing-library/svelte';

const h = vi.hoisted(() => ({
  invoke: vi.fn(),
  updateField: vi.fn(),
  save: vi.fn(),
  listAudioDevices: vi.fn(),
  toastError: vi.fn(),
  toastSuccess: vi.fn(),
  confirmDialog: vi.fn(async () => true),
}));

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => h.invoke(...args),
}));
vi.mock('@tauri-apps/plugin-updater', () => ({
  check: vi.fn(async () => ({ available: false, version: '', downloadAndInstall: vi.fn() })),
}));
vi.mock('@tauri-apps/plugin-process', () => ({
  exit: vi.fn(async () => {}),
}));
vi.mock('@tauri-apps/plugin-dialog', () => ({
  open: vi.fn(async () => null),
  save: vi.fn(async () => null),
}));
vi.mock('../stores/toasts.svelte', () => ({
  toasts: {
    error: (...args: unknown[]) => h.toastError(...args),
    success: (...args: unknown[]) => h.toastSuccess(...args),
    add: vi.fn(),
    list: [],
    destroy: vi.fn(),
  },
}));
vi.mock('../stores/confirm.svelte', () => ({
  confirmDialog: () => h.confirmDialog(),
}));
vi.mock('../stores/settings.svelte', () => ({
  settings: {
    state: {
      theme: 'system',
      language: 'en-US',
      specialty: null,
      translation_provider_language: 'en',
      auto_update_check: false,
      tos_accepted_at: null,
      input_device: null,
      storage_path: null,
      autosave_interval_secs: 60,
      screenshot_ocr_hotkey_enabled: true,
      screenshot_ocr_hotkey: 'CmdOrCtrl+Alt+O',
    },
    updateField: (...args: unknown[]) => h.updateField(...args),
    save: (...args: unknown[]) => h.save(...args),
  },
}));
vi.mock('../stores/remoteAi.svelte', () => ({
  remoteAi: { ocrMode: 'local', serverLabel: '' },
}));
vi.mock('../api/specialty', () => ({
  listSpecialtyPacks: vi.fn(async () => []),
}));
vi.mock('../api/audio', () => ({
  listAudioDevices: (...args: unknown[]) => h.listAudioDevices(...args),
  runMicrophoneProbe: vi.fn(),
}));
vi.mock('../api/support', () => ({
  exportSupportBundle: vi.fn(),
}));
vi.mock('../api/screenshotOcr', () => ({
  DEFAULT_OCR_HOTKEY: 'CmdOrCtrl+Alt+O',
  captureRegionOcr: vi.fn(),
  toastOcrFailure: vi.fn(),
  toastOcrOutcome: vi.fn(),
}));

import { updater } from '../stores/updater.svelte';
import UpdateBanner from './UpdateBanner.svelte';
import About from './settings/About.svelte';
import TermsGate from './TermsGate.svelte';
import ScreenshotOcrSection from './settings/sections/ScreenshotOcrSection.svelte';
import GeneralBasics from './settings/sections/GeneralBasics.svelte';
import StepUpdates from './onboarding/StepUpdates.svelte';
import StepLanguage from './onboarding/StepLanguage.svelte';
import StepMic from './onboarding/StepMic.svelte';
import StepFolder from './onboarding/StepFolder.svelte';

beforeEach(() => {
  vi.clearAllMocks();
  vi.stubGlobal('__APP_VERSION__', '0.93.2');
  updater.state = 'idle';
  updater.restartError = null;
  updater.pendingRestart = null;
  vi.spyOn(console, 'error').mockImplementation(() => {});
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe('P1-40: structured Rust AppError formatting (never [object Object])', () => {
  it('UpdateBanner Restart now shows clinician refusal guidance once (no [object Object], no double toast)', async () => {
    updater.state = 'installed';
    updater.pendingRestart = '0.94.0';
    h.invoke.mockRejectedValueOnce({
      kind: 'Other',
      message: 'RESTART_REFUSED_RECORDING_ACTIVE: stop the recording first',
    });

    render(UpdateBanner);
    await fireEvent.click(screen.getByRole('button', { name: 'Restart now' }));

    await waitFor(() => {
      expect(screen.getByText(/stop the recording first/i)).toBeTruthy();
    });
    expect(document.body.textContent).not.toContain('[object Object]');
    expect(h.toastError).toHaveBeenCalledTimes(1);
    expect(h.toastError.mock.calls[0][0]).toContain('stop the recording first');
  });

  it('About Restart now shows save-failed refusal guidance once on structured AppError', async () => {
    updater.state = 'installed';
    updater.pendingRestart = '0.94.0';
    h.invoke.mockRejectedValueOnce({
      kind: 'Other',
      message: 'RESTART_REFUSED_SAVE_FAILED: flush timed out',
    });

    render(About);
    await fireEvent.click(screen.getByRole('button', { name: 'Restart now' }));

    await waitFor(() => {
      expect(screen.getByText(/pending edit could not be saved/i)).toBeTruthy();
    });
    expect(document.body.textContent).not.toContain('[object Object]');
    expect(h.toastError).toHaveBeenCalledTimes(1);
  });

  it('TermsGate formats structured AppError when accepting ToS fails', async () => {
    h.updateField.mockRejectedValueOnce({ kind: 'Database', message: 'disk full' });

    render(TermsGate);
    await fireEvent.click(screen.getByRole('button', { name: /accept the Terms of Service/i }));

    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('disk full');
    expect(alert.textContent).not.toContain('[object Object]');
  });

  it('ScreenshotOcrSection formats structured AppError on toggle and invalid hotkey save', async () => {
    h.updateField
      .mockRejectedValueOnce({ kind: 'Config', message: 'hotkey busy' })
      .mockRejectedValueOnce({ kind: 'Config', message: 'invalid accelerator syntax' });

    render(ScreenshotOcrSection);
    await fireEvent.click(screen.getByRole('checkbox'));
    await waitFor(() => expect(h.toastError).toHaveBeenCalledWith('Failed to save setting: hotkey busy'));

    const input = screen.getByLabelText('Hotkey binding') as HTMLInputElement;
    await fireEvent.change(input, { target: { value: 'Bad+Key' } });
    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('invalid accelerator syntax');
    expect(alert.textContent).not.toContain('[object Object]');
  });

  it('GeneralBasics formats structured AppError when re-running setup wizard fails', async () => {
    h.updateField.mockRejectedValueOnce({ kind: 'Database', message: 'settings write locked' });

    render(GeneralBasics);
    await fireEvent.click(screen.getByRole('button', { name: /Run setup wizard/i }));

    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('settings write locked');
    expect(alert.textContent).not.toContain('[object Object]');
  });

  it('Onboarding StepUpdates, StepLanguage, StepMic, StepFolder format structured AppErrors cleanly', async () => {
    // StepUpdates
    h.updateField.mockRejectedValueOnce({ kind: 'Config', message: 'updates save failed' });
    render(StepUpdates, { onNext: vi.fn(), onBack: vi.fn(), onSkip: vi.fn() });
    await fireEvent.click(screen.getByRole('button', { name: /Next/i }));
    expect((await screen.findByRole('alert')).textContent).toContain('updates save failed');
    cleanup();

    // StepLanguage
    h.save.mockRejectedValueOnce({ kind: 'Config', message: 'unknown specialty pack' });
    render(StepLanguage, { onNext: vi.fn(), onBack: vi.fn(), onSkip: vi.fn() });
    await fireEvent.click(screen.getByRole('button', { name: /Next/i }));
    expect((await screen.findByRole('alert')).textContent).toContain('unknown specialty pack');
    cleanup();

    // StepMic
    h.listAudioDevices.mockResolvedValueOnce([{ name: 'USB Mic', is_default: false, is_input: true }]);
    h.updateField.mockRejectedValueOnce({ kind: 'Config', message: 'mic save rejected' });
    render(StepMic, { onNext: vi.fn(), onBack: vi.fn(), onSkip: vi.fn() });
    const select = (await screen.findByLabelText('Input device')) as HTMLSelectElement;
    await waitFor(() => expect(select.disabled).toBe(false));
    await fireEvent.change(select, { target: { value: 'USB Mic' } });
    await fireEvent.click(screen.getByRole('button', { name: /Next/i }));
    expect((await screen.findByRole('alert')).textContent).toContain('mic save rejected');
    cleanup();

    // StepFolder
    h.updateField.mockRejectedValueOnce({ kind: 'Io', message: 'folder unwritable' });
    const onFinish = vi.fn(async () => {
      throw { kind: 'Io', message: 'finish persistence failed' };
    });
    render(StepFolder, { isLastStep: true, onFinish, onBack: vi.fn() });
    await fireEvent.click(screen.getByRole('button', { name: /Done/i }));
    const folderAlert = await screen.findByRole('alert');
    expect(folderAlert.textContent).toContain('finish persistence failed');
    expect(folderAlert.textContent).not.toContain('[object Object]');
  });
});
