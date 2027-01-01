import { describe, it, expect, vi, beforeEach } from 'vitest';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
vi.mock('./invokeWithOfflineHandling', () => ({
  invokeWithOfflineHandling: vi.fn(),
  OfflineCancelled: class OfflineCancelled extends Error {},
}));

import { invoke } from '@tauri-apps/api/core';
import { invokeWithOfflineHandling, OfflineCancelled } from './invokeWithOfflineHandling';
import {
  captureCancel,
  captureStart,
  captureStop,
  clearSession,
  exportSession,
  getSession,
  speak,
  startSession,
  supportedLanguages,
  textUtterance,
} from './translation';

const invokeMock = vi.mocked(invoke);
const offlineInvokeMock = vi.mocked(invokeWithOfflineHandling);

beforeEach(() => {
  invokeMock.mockReset();
  invokeMock.mockResolvedValue(undefined);
  offlineInvokeMock.mockReset();
  offlineInvokeMock.mockResolvedValue(undefined);
});

describe('translation api', () => {
  it('session lifecycle wrappers invoke raw invoke with camelCase args (never offline retry)', async () => {
    await supportedLanguages();
    expect(invokeMock).toHaveBeenCalledWith('translation_supported_languages');

    await startSession('es', 'en');
    expect(invokeMock).toHaveBeenCalledWith('translation_start_session', {
      patientLang: 'es',
      providerLang: 'en',
    });

    await getSession();
    expect(invokeMock).toHaveBeenCalledWith('translation_get_session');

    await clearSession();
    expect(invokeMock).toHaveBeenCalledWith('translation_clear_session');

    await exportSession();
    expect(invokeMock).toHaveBeenCalledWith('translation_export_session');

    expect(offlineInvokeMock).not.toHaveBeenCalled();
  });

  it('captureCancel invokes raw invoke (NOT invokeWithOfflineHandling)', async () => {
    await captureCancel();
    expect(invokeMock).toHaveBeenCalledWith('translation_capture_cancel');

    expect(offlineInvokeMock).not.toHaveBeenCalled();
  });

  it('captureStart, captureStop, and textUtterance route through invokeWithOfflineHandling with recordingSaved: false', async () => {
    await captureStart('patient');
    expect(offlineInvokeMock).toHaveBeenCalledWith(
      'translation_capture_start',
      { speaker: 'patient' },
      { recordingSaved: false }
    );

    await captureStop();
    expect(offlineInvokeMock).toHaveBeenCalledWith(
      'translation_capture_stop',
      {},
      { recordingSaved: false }
    );

    await textUtterance('provider', 'hello');
    expect(offlineInvokeMock).toHaveBeenCalledWith(
      'translation_text_utterance',
      { speaker: 'provider', text: 'hello' },
      { recordingSaved: false }
    );

    expect(invokeMock).not.toHaveBeenCalled();
  });

  it('speak invokes raw invoke with text and language', async () => {
    await speak('Buenos días', 'es');
    expect(invokeMock).toHaveBeenCalledWith('translation_speak', {
      text: 'Buenos días',
      language: 'es',
    });
    expect(offlineInvokeMock).not.toHaveBeenCalled();
  });

  it('propagates invoke and OfflineCancelled rejections verbatim', async () => {
    const err = { kind: 'Translation', message: 'no session' };
    offlineInvokeMock.mockRejectedValueOnce(err);
    await expect(captureStop()).rejects.toBe(err);

    const cancelled = new OfflineCancelled('cancel');
    offlineInvokeMock.mockRejectedValueOnce(cancelled);
    await expect(textUtterance('provider', 'hi')).rejects.toBe(cancelled);
  });
});
