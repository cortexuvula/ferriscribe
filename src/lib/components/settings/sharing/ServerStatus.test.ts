// @vitest-environment jsdom
import { cleanup, render, screen, fireEvent, waitFor } from '@testing-library/svelte';
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';

const mockInvoke = vi.fn();
const mockListen = vi.fn();
const mockConfirm = vi.fn();

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args),
}));
vi.mock('@tauri-apps/api/event', () => ({
  listen: (...args: unknown[]) => mockListen(...args),
}));
vi.mock('../../../stores/confirm.svelte', () => ({
  confirmDialog: (...args: unknown[]) => mockConfirm(...args),
}));
vi.mock('../../../api/sharing', () => ({
  renameClient: vi.fn(async () => undefined),
}));
vi.mock('qrcode', () => ({
  default: { toCanvas: vi.fn(async () => undefined) },
}));

import ServerStatus from './ServerStatus.svelte';

describe('ServerStatus concurrency guidance with only Tauri IPC mocked', () => {
  let ui: typeof import('@testing-library/svelte/pure');
  let Component: typeof ServerStatus;

  beforeAll(async () => {
    vi.resetModules();
    vi.doUnmock('../../../stores/confirm.svelte');
    vi.doUnmock('../../../api/sharing');
    vi.doUnmock('qrcode');
    ui = await import('@testing-library/svelte/pure');
    ({ default: Component } = await import('./ServerStatus.svelte'));
  });

  afterEach(() => ui.cleanup());

  it('shows actionable static office-server guidance without patient content', async () => {
    const privateContent = ['SYNTHETIC-PATIENT-U7', 'SYNTHETIC-TRANSCRIPT-U7', 'SYNTHETIC-SOAP-U7'];
    mockListen.mockResolvedValue(() => {});
    mockInvoke.mockImplementation(async (command: string) => {
      if (command === 'sharing_status') {
        return {
          ...okStatus,
          patient: privateContent[0],
          transcript: privateContent[1],
          soap_note: privateContent[2],
        };
      }
      if (command === 'list_paired_clients') return [];
      if (command === 'pairing_qr') return '';
      throw new Error(`Unexpected IPC command: ${command}`);
    });

    const { container } = ui.render(Component);
    expect(ui.screen.getByRole('heading', { name: 'This machine is the office server' })).toBeTruthy();
    const hint = ui.screen.getByRole('note');
    expect(hint.classList.contains('info')).toBe(true);
    expect(hint.textContent).toContain('FerriScribe queues concurrent client requests automatically');
    expect(hint.textContent).toContain('oMLX supports continuous batching');
    expect(hint.textContent).toContain('OLLAMA_NUM_PARALLEL');
    expect(hint.textContent).toContain('OLLAMA_MAX_LOADED_MODELS');
    expect(hint.textContent).toContain('2–4');
    expect(hint.textContent).toContain('at least 2');
    expect(hint.closest('details')).toBeNull();
    await ui.waitFor(() => expect(mockInvoke).toHaveBeenCalledWith('pairing_qr'));
    for (const text of privateContent) expect(container.textContent).not.toContain(text);
  });
});

const okStatus = {
  enabled: true,
  ollama_ok: true,
  whisper_ok: true,
  stt_engine: 'whisper',
  stt_model: 'large-v3-turbo',
  lmstudio_ok: false,
  omlx_ok: false,
  mdns_ok: true,
  pairing_ok: true,
  paired_clients: 1,
};

describe('ServerStatus.svelte (#40)', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockListen.mockResolvedValue(() => {});
    mockConfirm.mockResolvedValue(true);
  });

  afterEach(cleanup);

  it('catches refresh/listen errors without unhandled rejections and surfaces revoke/stop errors', async () => {
    const errSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    try {
      mockListen.mockRejectedValueOnce(new Error('event bus down'));
      mockInvoke.mockImplementation((cmd: string) => {
        if (cmd === 'sharing_status') return Promise.resolve(okStatus);
        if (cmd === 'list_paired_clients') return Promise.resolve([{ id: 7, label: 'Exam Room 1' }]);
        if (cmd === 'pairing_qr') return Promise.resolve('ferriscribe://pair?code=123456');
        if (cmd === 'revoke_client') return Promise.reject(new Error('revoke failed'));
        if (cmd === 'stop_sharing') return Promise.reject(new Error('stop failed'));
        return Promise.resolve(null);
      });

      render(ServerStatus);
      await waitFor(() => expect(screen.getByText('Exam Room 1')).toBeTruthy());

      await fireEvent.click(screen.getByRole('button', { name: 'Revoke' }));
      await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('revoke failed'));

      await fireEvent.click(screen.getByRole('button', { name: 'Stop sharing' }));
      await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('stop failed'));
    } finally {
      errSpy.mockRestore();
    }
  });

  it('discards out-of-order refresh responses so stale status does not overwrite newer state', async () => {
    let resolveFirstStatus!: (v: unknown) => void;
    let statusCalls = 0;
    let readinessHandler: (() => void) | null = null;
    mockListen.mockImplementation(async (_ev: string, cb: () => void) => {
      readinessHandler = cb;
      return () => {};
    });
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'sharing_status') {
        statusCalls += 1;
        if (statusCalls === 1) {
          return new Promise((resolve) => { resolveFirstStatus = resolve; });
        }
        return Promise.resolve({ ...okStatus, lmstudio_ok: true });
      }
      if (cmd === 'list_paired_clients') return Promise.resolve([]);
      if (cmd === 'pairing_qr') return Promise.resolve('ferriscribe://pair?code=123456');
      return Promise.resolve(null);
    });

    render(ServerStatus);
    await waitFor(() => expect(readinessHandler).not.toBeNull());

    // Newer readiness-triggered refresh resolves with lmstudio_ok: true.
    readinessHandler!();
    await waitFor(() => {
      const rows = Array.from(document.querySelectorAll('.status-row'));
      const lms = rows.find((r) => r.textContent?.includes('LM Studio'));
      expect(lms?.classList.contains('ok')).toBe(true);
    });

    // Older first refresh resolves late with lmstudio_ok: false — must be discarded.
    resolveFirstStatus({ ...okStatus, lmstudio_ok: false });
    await new Promise((r) => setTimeout(r, 0));
    const rows = Array.from(document.querySelectorAll('.status-row'));
    const lms = rows.find((r) => r.textContent?.includes('LM Studio'));
    expect(lms?.classList.contains('ok')).toBe(true);
  });
});
