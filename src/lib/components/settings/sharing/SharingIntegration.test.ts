// @vitest-environment jsdom
/**
 * Real-wiring integration tests for Settings → Sharing (U7):
 * - Mounts the REAL Sharing.svelte, SharingModes.svelte, ClientPair.svelte,
 *   ConditionChipSync.svelte, UserDictionarySync.svelte, ContentSync.svelte,
 *   real `settings` store, real `usePairing` composable, real `confirmStore`,
 *   and real `src/lib/api/*` wrappers.
 * - Fakes ONLY the external Tauri IPC boundary (`@tauri-apps/api/core` invoke
 *   and `@tauri-apps/api/event` listen).
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor } from '@testing-library/svelte';

const invokeMock = vi.fn();

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(async () => () => {}),
}));

import Sharing from '../Sharing.svelte';
import { settings } from '../../../stores/settings.svelte';
import { confirmStore } from '../../../stores/confirm.svelte';

const SAMPLE_FP = `sha256:${'ab12cd34ef567890'.repeat(4)}`;

describe('Settings Sharing real-wiring integration (U7)', () => {
  let persistedConfig: Record<string, unknown>;
  let pairedEndpoint: Record<string, unknown> | null;
  let ipcLog: string[];

  beforeEach(() => {
    vi.clearAllMocks();
    ipcLog = [];
    pairedEndpoint = null;
    persistedConfig = {
      ...settings.state,
      sync_condition_chips: false,
      sync_user_dictionary: false,
      sync_content: false,
    };
    settings.state = {
      ...settings.state,
      sync_condition_chips: false,
      sync_user_dictionary: false,
      sync_content: false,
    };
    vi.spyOn(console, 'error').mockImplementation(() => {});

    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      ipcLog.push(cmd);
      switch (cmd) {
        case 'sharing_status':
          return { enabled: false };
        case 'paired_endpoint':
          return pairedEndpoint;
        case 'get_settings':
          return { ...persistedConfig };
        case 'save_settings': {
          const next = (args?.config ?? args?.settings ?? args) as Record<string, unknown>;
          persistedConfig = { ...persistedConfig, ...next };
          return undefined;
        }
        case 'suggested_client_label':
          return 'Exam Room 4';
        case 'discover_servers':
          return [
            {
              instance_name: 'Office Hub._ferriscribe._tcp.local.',
              host: 'office-hub.local',
              addresses: ['192.168.10.20'],
              tailscale_addresses: ['office-hub.tail.ts.net'],
              ports: {
                ollama: 11435,
                whisper: 8081,
                pairing: 11436,
                lmstudio: null,
                omlx: null,
                vocab: 11437,
              },
              version: '0.97.0',
              tls_fingerprint: SAMPLE_FP,
            },
          ];
        case 'discover_via_tailscale':
          return [];
        case 'pair_with_server': {
          pairedEndpoint = {
            lan: args?.lan ?? null,
            tailscale: args?.tailscale ?? null,
            ports: args?.ports,
            label: args?.label ?? 'Exam Room 4',
            tls_fingerprint: args?.tlsFingerprint ?? null,
          };
          return undefined;
        }
        case 'unpair': {
          pairedEndpoint = null;
          return undefined;
        }
        case 'fetch_remote_ai_capabilities':
        case 'remote_ai_capabilities':
          return { providers: [], default_model: null };
        case 'sync_condition_chips_cmd':
          return [];
        case 'subscribe_condition_chips':
          return undefined;
        case 'sync_user_dictionary_cmd':
          return ['amoxicillin'];
        case 'subscribe_user_dictionary':
          return undefined;
        default:
          return null;
      }
    });
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it('pairs via discovery PIN with TLS fingerprint snippet, refreshes SharingModes sync toggles, toggles chip/dictionary SSE, and hides toggles on unpair', async () => {
    render(Sharing);

    // Wait for SharingModes onMount refresh() to settle before selecting mode.
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith('paired_endpoint'));
    expect(screen.queryByLabelText(/Sync known condition chips/i)).toBeNull();
    expect(screen.queryByLabelText(/Sync custom spellcheck dictionary/i)).toBeNull();

    // Switch mode to client -> ClientPair discovers the TLS-enabled office server.
    const clientRadio = screen.getByLabelText(/This machine connects to an office server/i);
    await fireEvent.click(clientRadio);
    await waitFor(() => screen.getByText('Office Hub'));

    // Click Connect -> displays formatted short TLS fingerprint snippet next to PIN input.
    await fireEvent.click(screen.getByRole('button', { name: 'Connect' }));
    const fpSnippet = await waitFor(() => screen.getByTestId('tls-fingerprint-snippet'));
    expect(fpSnippet.textContent).toContain('AB12:CD34:EF56:7890');

    // Submit 6-digit PIN -> forwards tlsFingerprint and triggers SharingModes.refresh().
    const pinInput = screen.getByPlaceholderText('123456') as HTMLInputElement;
    await fireEvent.input(pinInput, { target: { value: '654321' } });
    await fireEvent.click(screen.getAllByRole('button', { name: 'Pair' })[0]);

    await waitFor(() => screen.getByText('Paired'));
    expect(invokeMock).toHaveBeenCalledWith(
      'pair_with_server',
      expect.objectContaining({
        lan: '192.168.10.20',
        tailscale: 'office-hub.tail.ts.net',
        code: '654321',
        label: 'Exam Room 4',
        tlsFingerprint: SAMPLE_FP,
      }),
    );

    // SharingModes refreshed automatically -> ConditionChipSync, UserDictionarySync,
    // and ContentSync must now be visible without reloading the panel.
    const chipToggle = (await waitFor(() =>
      screen.getByLabelText(/Sync known condition chips/i),
    )) as HTMLInputElement;
    const dictToggle = screen.getByLabelText(
      /Sync custom spellcheck dictionary/i,
    ) as HTMLInputElement;
    expect(screen.getByLabelText(/Sync patient content via Tailscale/i)).toBeTruthy();

    // Toggle UserDictionarySync ON -> persists save_settings, then syncs + subscribes SSE.
    ipcLog.length = 0;
    await fireEvent.click(dictToggle);
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith('subscribe_user_dictionary'),
    );
    expect(persistedConfig.sync_user_dictionary).toBe(true);
    expect(ipcLog).toEqual([
      'save_settings',
      'sync_user_dictionary_cmd',
      'subscribe_user_dictionary',
    ]);

    // Toggle UserDictionarySync OFF -> persists false and calls subscribe_user_dictionary to cancel SSE.
    ipcLog.length = 0;
    await fireEvent.click(dictToggle);
    await waitFor(() =>
      expect(ipcLog).toEqual(['save_settings', 'subscribe_user_dictionary']),
    );
    expect(persistedConfig.sync_user_dictionary).toBe(false);

    // Toggle ConditionChipSync ON -> persists, syncs, AND invokes subscribe_condition_chips.
    ipcLog.length = 0;
    await fireEvent.click(chipToggle);
    await waitFor(() =>
      expect(ipcLog).toEqual([
        'save_settings',
        'sync_condition_chips_cmd',
        'subscribe_condition_chips',
      ]),
    );

    // Toggle ConditionChipSync OFF -> persists false and invokes subscribe_condition_chips to unsubscribe.
    ipcLog.length = 0;
    await fireEvent.click(chipToggle);
    await waitFor(() =>
      expect(ipcLog).toEqual(['save_settings', 'subscribe_condition_chips']),
    );

    // Unpair via ClientPair -> confirms via real confirmStore, invokes unpair,
    // refreshes SharingModes, and hides sync toggles immediately.
    await fireEvent.click(screen.getByRole('button', { name: 'Unpair' }));
    await waitFor(() => expect(confirmStore.state.open).toBe(true));
    confirmStore.settle(true);

    await waitFor(() =>
      expect(screen.queryByLabelText(/Sync custom spellcheck dictionary/i)).toBeNull(),
    );
    expect(screen.queryByLabelText(/Sync known condition chips/i)).toBeNull();
  });

  it('parses valid tf= from pairing URLs and rejects malformed tf= without invoking pair_with_server', async () => {
    render(Sharing);
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith('paired_endpoint'));
    await fireEvent.click(
      screen.getByLabelText(/This machine connects to an office server/i),
    );
    await waitFor(() => screen.getByPlaceholderText('ferriscribe://pair?...'));

    const urlInput = screen.getByPlaceholderText('ferriscribe://pair?...') as HTMLInputElement;
    const pairButtons = screen.getAllByRole('button', { name: 'Pair' });
    const pastePairBtn = pairButtons[pairButtons.length - 1];

    // Malformed tf= -> rejected inline, pair_with_server NOT called.
    await fireEvent.input(urlInput, {
      target: {
        value: 'ferriscribe://pair?lan=10.0.0.9&code=112233&pp=11436&op=11435&wp=8081&tf=not-valid',
      },
    });
    await fireEvent.click(pastePairBtn);
    await waitFor(() =>
      expect(screen.getByRole('alert').textContent).toContain('invalid TLS fingerprint'),
    );
    expect(invokeMock).not.toHaveBeenCalledWith('pair_with_server', expect.anything());

    // Valid uppercase tf= -> normalized to lowercase and forwarded.
    const upperFp = `SHA256:${'AB12CD34EF567890'.repeat(4)}`;
    await fireEvent.input(urlInput, {
      target: {
        value: `ferriscribe://pair?lan=10.0.0.9&code=112233&pp=11436&op=11435&wp=8081&tf=${encodeURIComponent(upperFp)}`,
      },
    });
    await fireEvent.click(pastePairBtn);
    await waitFor(() => screen.getByText('Paired'));
    expect(invokeMock).toHaveBeenCalledWith(
      'pair_with_server',
      expect.objectContaining({
        lan: '10.0.0.9',
        code: '112233',
        tlsFingerprint: SAMPLE_FP,
      }),
    );
  });
});
