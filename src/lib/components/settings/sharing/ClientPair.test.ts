// @vitest-environment jsdom
import { cleanup, render, screen, fireEvent, waitFor } from '@testing-library/svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const mockInvoke = vi.fn();
const mockSettingsLoad = vi.fn(async () => true);
const mockRemoteAiRefresh = vi.fn(async () => {});
const mockRemoteAiReset = vi.fn();

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args),
}));
vi.mock('../../../api/sharing', () => ({
  suggestedClientLabel: vi.fn(async () => 'Exam Room 2'),
}));
vi.mock('../../../stores/settings.svelte', () => ({
  settings: { load: () => mockSettingsLoad() },
}));
vi.mock('../../../stores/remoteAi.svelte', () => ({
  remoteAi: { refresh: () => mockRemoteAiRefresh(), reset: () => mockRemoteAiReset() },
}));
vi.mock('../../../stores/confirm.svelte', () => ({
  confirmDialog: vi.fn(async () => true),
}));

import ClientPair from './ClientPair.svelte';

describe('ClientPair.svelte', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  afterEach(() => {
    cleanup();
  });

  it('pairs with a discovered server via inline 6-digit PIN without calling window.prompt', async () => {
    const promptSpy = vi.fn();
    vi.stubGlobal('prompt', promptSpy);

    let paired = false;
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'paired_endpoint') {
        return Promise.resolve(
          paired
            ? {
                lan: '192.168.1.50',
                tailscale: null,
                ports: { ollama: 11435, whisper: 8081, pairing: 11436, lmstudio: null, omlx: null, vocab: null },
                label: 'Exam Room 2',
              }
            : null,
        );
      }
      if (cmd === 'discover_servers') {
        return Promise.resolve([
          {
            instance_name: 'Main Office._ferriscribe._tcp.local.',
            host: 'clinic-mac.local',
            addresses: ['192.168.1.50'],
            tailscale_addresses: [],
            ports: { ollama: 11435, whisper: 8081, pairing: 11436, lmstudio: null, omlx: null, vocab: null },
            version: '1',
          },
        ]);
      }
      if (cmd === 'discover_via_tailscale') return Promise.resolve([]);
      if (cmd === 'pair_with_server') {
        paired = true;
        return Promise.resolve(undefined);
      }
      return Promise.resolve(null);
    });

    try {
      render(ClientPair);
      await waitFor(() => screen.getByText('Main Office'));
      expect(screen.getByText('clinic-mac.local')).toBeTruthy();

      await fireEvent.click(screen.getByRole('button', { name: 'Connect' }));
      expect(promptSpy).not.toHaveBeenCalled();

      const pinInput = screen.getByPlaceholderText('123456') as HTMLInputElement;
      await fireEvent.input(pinInput, { target: { value: '424242' } });
      await fireEvent.keyDown(pinInput, { key: 'Enter' });

      await waitFor(() => screen.getByText('Paired'));
      expect(mockInvoke).toHaveBeenCalledWith(
        'pair_with_server',
        expect.objectContaining({ lan: '192.168.1.50', code: '424242', label: 'Exam Room 2' }),
      );
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it('surfaces discovery errors inline and handles ferriscribe-pair-url deep links', async () => {
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'paired_endpoint') return Promise.resolve(null);
      if (cmd === 'discover_servers') return Promise.reject(new Error('mDNS disabled'));
      if (cmd === 'discover_via_tailscale') return Promise.resolve([]);
      if (cmd === 'pair_with_server') return Promise.resolve(undefined);
      return Promise.resolve(null);
    });

    render(ClientPair);
    await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('mDNS disabled'));

    window.dispatchEvent(
      new CustomEvent('ferriscribe-pair-url', {
        detail: '  ferriscribe://pair?lan=10.0.0.5&code=777888&pp=11436&op=11435&wp=8081  ',
      }),
    );

    await waitFor(() =>
      expect(mockInvoke).toHaveBeenCalledWith(
        'pair_with_server',
        expect.objectContaining({ lan: '10.0.0.5', code: '777888' }),
      ),
    );
  });

  it('does not leak window ferriscribe-pair-url listener or start discovery on early unmount (#39)', async () => {
    let resolvePaired!: (v: unknown) => void;
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'paired_endpoint') {
        return new Promise((resolve) => { resolvePaired = resolve; });
      }
      return Promise.resolve(null);
    });

    const view = render(ClientPair);
    // Unmount before paired_endpoint resolves.
    view.unmount();
    resolvePaired(null);
    await new Promise((r) => setTimeout(r, 0));

    // Dispatching ferriscribe-pair-url after unmount must NOT invoke pair_with_server.
    window.dispatchEvent(
      new CustomEvent('ferriscribe-pair-url', {
        detail: 'ferriscribe://pair?lan=10.0.0.5&code=777888&pp=11436&op=11435&wp=8081',
      }),
    );
    await new Promise((r) => setTimeout(r, 0));

    expect(mockInvoke).not.toHaveBeenCalledWith('pair_with_server', expect.anything());
    expect(mockInvoke).not.toHaveBeenCalledWith('discover_servers', expect.anything());
  });

  it('shows TLS fingerprint snippet during discovered PIN pairing and invokes onStatusChange on pair/unpair', async () => {
    const fp = `sha256:${'1122334455667788'.repeat(4)}`;
    let paired = false;
    const onStatusChange = vi.fn();

    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'paired_endpoint') {
        return Promise.resolve(
          paired
            ? {
                lan: '192.168.1.50',
                tailscale: null,
                ports: { ollama: 11435, whisper: 8081, pairing: 11436, lmstudio: null, omlx: null, vocab: null },
                label: 'Exam Room 2',
                tls_fingerprint: fp,
              }
            : null,
        );
      }
      if (cmd === 'discover_servers') {
        return Promise.resolve([
          {
            instance_name: 'Secure Office._ferriscribe._tcp.local.',
            host: 'secure-mac.local',
            addresses: ['192.168.1.50'],
            tailscale_addresses: [],
            ports: { ollama: 11435, whisper: 8081, pairing: 11436, lmstudio: null, omlx: null, vocab: null },
            version: '1',
            tls_fingerprint: fp,
          },
        ]);
      }
      if (cmd === 'discover_via_tailscale') return Promise.resolve([]);
      if (cmd === 'pair_with_server') {
        paired = true;
        return Promise.resolve(undefined);
      }
      if (cmd === 'unpair') {
        paired = false;
        return Promise.resolve(undefined);
      }
      return Promise.resolve(null);
    });

    render(ClientPair, { onStatusChange });
    await waitFor(() => screen.getByText('Secure Office'));
    await fireEvent.click(screen.getByRole('button', { name: 'Connect' }));

    const snippet = screen.getByTestId('tls-fingerprint-snippet');
    expect(snippet.textContent).toContain('1122:3344:5566:7788');

    const pinInput = screen.getByPlaceholderText('123456') as HTMLInputElement;
    await fireEvent.input(pinInput, { target: { value: '123456' } });
    await fireEvent.click(screen.getAllByRole('button', { name: 'Pair' })[0]);

    await waitFor(() => screen.getByText('Paired'));
    expect(mockInvoke).toHaveBeenCalledWith(
      'pair_with_server',
      expect.objectContaining({ tlsFingerprint: fp }),
    );
    expect(onStatusChange).toHaveBeenCalledTimes(1);

    await fireEvent.click(screen.getByRole('button', { name: 'Unpair' }));
    await waitFor(() => expect(onStatusChange).toHaveBeenCalledTimes(2));
  });
});
