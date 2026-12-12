// @vitest-environment jsdom
import { render, screen, fireEvent, waitFor, cleanup, within } from '@testing-library/svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { AppConfig } from '../../types';
import type { RemoteAiCapabilities } from '../../api/sharing';

const PAIRED_HOST = '192.168.4.37';
const PAIRED_BEARER = 'synthetic-pairing-bearer';

const backend = vi.hoisted(() => ({
  committed: null as unknown as AppConfig,
  apiKeys: {
    ollama_api_key: null as string | null,
    lmstudio_api_key: null as string | null,
    omlx_api_key: null as string | null,
  } as Record<string, string | null>,
  pairingBearer: 'synthetic-pairing-bearer' as string | null,
  capabilities: vi.fn<() => Promise<RemoteAiCapabilities>>(),
  usePairedAiProvider: vi.fn(),
}));

vi.mock('../../api/settings', () => ({
  getSettings: vi.fn(async () => backend.committed),
  saveSettings: vi.fn(async (payload: AppConfig) => {
    backend.committed = payload;
  }),
  getApiKey: vi.fn(async (slot: string) => backend.apiKeys[slot] ?? null),
  setApiKey: vi.fn(async (slot: string, key: string) => {
    backend.apiKeys[slot] = key;
  }),
  testLmStudioConnection: vi.fn(async () => 'ok'),
  testOllamaConnection: vi.fn(async () => 'ok'),
  testOmlxConnection: vi.fn(async () => 'ok'),
}));

vi.mock('../../api/chat', () => ({
  listModels: vi.fn(async () => []),
  setActiveProvider: vi.fn(async () => true),
  reinitProviders: vi.fn(async () => []),
}));

vi.mock('../../api/sharing', () => ({
  getRemoteAiCapabilities: backend.capabilities,
  usePairedAiProvider: backend.usePairedAiProvider,
  pairedConnection: vi.fn(async () => ({ label: 'Clinic Mac' })),
}));

import AiRemoteSection from './AiRemoteSection.svelte';
import { settings } from '../../stores/settings.svelte';
import { remoteAi } from '../../stores/remoteAi.svelte';
import { getApiKey, saveSettings, setApiKey } from '../../api/settings';
import { listModels, reinitProviders } from '../../api/chat';

function pairedDoc(overrides: Partial<RemoteAiCapabilities> = {}): RemoteAiCapabilities {
  return {
    paired: true,
    active_uses_paired_server: true,
    uses_paired_server: true,
    legacy_server: false,
    server_label: 'Clinic Mac',
    active_provider: 'omlx',
    default_model: 'Qwen4-35B-A3B',
    default_translation_model: null,
    providers: [
      {
        id: 'ollama',
        label: 'Ollama',
        proxy_port: 11435,
        available: true,
        active: false,
        running: true,
        owned_by_pairing: true,
        adoptable_from_pairing: false,
        models: [{ id: 'qwen3:8b', name: 'qwen3:8b', model_type: 'llm', clinical: true, ocr: false }],
      },
      {
        id: 'lmstudio',
        label: 'LM Studio',
        proxy_port: null,
        available: false,
        active: false,
        running: false,
        owned_by_pairing: false,
        adoptable_from_pairing: false,
        models: [],
      },
      {
        id: 'omlx',
        label: 'oMLX',
        proxy_port: 8001,
        available: true,
        active: true,
        running: true,
        owned_by_pairing: true,
        adoptable_from_pairing: false,
        models: [
          { id: 'Qwen4-35B-A3B', name: 'Qwen4-35B-A3B', model_type: 'llm', clinical: true, ocr: false },
          { id: 'GLM-OCR-bf16', name: 'GLM-OCR-bf16', model_type: 'vlm', clinical: false, ocr: true },
        ],
      },
    ],
    ocr: {
      available: true,
      provider: 'omlx',
      default_model: 'GLM-OCR-bf16',
      configured_on_server: true,
    },
    ...overrides,
  };
}

const MANUAL_DOC: RemoteAiCapabilities = {
  paired: true,
  active_uses_paired_server: false,
  uses_paired_server: false,
  legacy_server: false,
  server_label: '',
  active_provider: '',
  default_model: '',
  default_translation_model: null,
  providers: [],
  ocr: { available: false, provider: null, default_model: null, configured_on_server: false },
};

function isActiveOwnedPaired(): boolean {
  const cfg = backend.committed;
  const provider = cfg.ai_provider;
  const host =
    provider === 'ollama'
      ? cfg.ollama_host
      : provider === 'omlx'
        ? cfg.omlx_host
        : cfg.lmstudio_host;
  const slot = `${provider}_api_key`;
  const storedKey = backend.apiKeys[slot] ?? null;
  const keyOwned = storedKey === null || storedKey === backend.pairingBearer;
  return host === PAIRED_HOST && keyOwned;
}

function discoveryReadsCommittedConfig(doc: RemoteAiCapabilities = pairedDoc()) {
  backend.capabilities.mockImplementation(async () => (isActiveOwnedPaired() ? doc : MANUAL_DOC));
}

function pairedConfig(overrides: Partial<AppConfig> = {}): AppConfig {
  return {
    ...settings.state,
    ai_provider: 'omlx',
    ai_model: 'Qwen4-35B-A3B',
    ocr_model: 'GLM-OCR-bf16',
    translation_model: null,
    omlx_host: PAIRED_HOST,
    omlx_port: 8001,
    ollama_host: PAIRED_HOST,
    ollama_port: 11435,
    lmstudio_host: 'localhost',
    lmstudio_port: 1234,
    ...overrides,
  };
}

const settle = () => new Promise<void>((resolve) => setTimeout(resolve, 40));

const heldSaves: Array<() => void> = [];

function holdNextSave(): () => Promise<void> {
  let commit: (() => void) | undefined;
  let reached!: () => void;
  const inFlight = new Promise<void>((resolve) => {
    reached = resolve;
  });
  vi.mocked(saveSettings).mockImplementationOnce(async (payload) => {
    reached();
    await new Promise<void>((resolve) => {
      commit = resolve;
    });
    backend.committed = payload;
  });
  heldSaves.push(() => commit?.());
  return async () => {
    await inFlight;
    commit!();
  };
}

function failNextSave() {
  let fail!: (reason: Error) => void;
  vi.mocked(saveSettings).mockImplementationOnce(
    () =>
      new Promise<void>((_resolve, reject) => {
        fail = reject;
      }),
  );
  heldSaves.push(() => fail(new Error('test teardown release')));
  return (reason: Error) => fail(reason);
}

beforeEach(async () => {
  remoteAi.reset();
  backend.apiKeys = {
    ollama_api_key: null,
    lmstudio_api_key: null,
    omlx_api_key: null,
  };
  backend.pairingBearer = PAIRED_BEARER;
  backend.committed = pairedConfig();
  vi.mocked(saveSettings).mockReset();
  vi.mocked(saveSettings).mockImplementation(async (payload) => {
    backend.committed = payload;
  });
  vi.mocked(getApiKey).mockReset();
  vi.mocked(getApiKey).mockImplementation(async (slot) => backend.apiKeys[slot] ?? null);
  vi.mocked(setApiKey).mockReset();
  vi.mocked(setApiKey).mockImplementation(async (slot, key) => {
    backend.apiKeys[slot] = key;
  });
  vi.mocked(listModels).mockReset();
  vi.mocked(listModels).mockResolvedValue([]);
  vi.mocked(reinitProviders).mockReset();
  vi.mocked(reinitProviders).mockResolvedValue([]);
  backend.usePairedAiProvider.mockReset();
  backend.capabilities.mockReset();
  discoveryReadsCommittedConfig();
  await settings.load();
});

function pairedTestButton(container: HTMLElement): HTMLButtonElement {
  const card = container.querySelector('.paired-card') as HTMLElement;
  return within(card).getByRole('button', { name: 'Test Connection' }) as HTMLButtonElement;
}

afterEach(async () => {
  cleanup();
  heldSaves.splice(0).forEach((release) => release());
  await settle();
});

describe('AiRemoteSection against the real SettingsStore', () => {
  it('drops paired card only after a delayed Host save commits, and preserves it on rollback', async () => {
    const { container } = render(AiRemoteSection);
    await screen.findByText(/Clinic Mac · Connected/);

    // 1. Delayed save that rolls back must preserve the paired card.
    const rejectSave = failNextSave();
    const omlxHost = container.querySelector('#omlx-host') as HTMLInputElement;
    omlxHost.value = 'localhost';
    await fireEvent.change(omlxHost);
    await settle();
    expect(screen.getByText(/Clinic Mac · Connected/)).toBeTruthy();

    rejectSave(new Error('disk full'));
    await settle();
    expect(screen.getByText(/Clinic Mac · Connected/)).toBeTruthy();
    expect(settings.state.omlx_host).toBe(PAIRED_HOST);

    // 2. Delayed save that commits drops paired card only AFTER commit.
    const commitSave = holdNextSave();
    omlxHost.value = 'localhost';
    await fireEvent.change(omlxHost);
    await settle();
    // Still paired while save is in flight.
    expect(screen.getByText(/Clinic Mac · Connected/)).toBeTruthy();

    await commitSave();
    await waitFor(() => expect(screen.queryByText(/Clinic Mac · Connected/)).toBeNull());
    expect(screen.getByText('Server configuration')).toBeTruthy();
  });

  it('drops stale older paired Test Connection when a newer custom Host save commits', async () => {
    const { container } = render(AiRemoteSection);
    await screen.findByText(/Clinic Mac · Connected/);

    // Hold the paired Test Connection capability response in flight.
    let resolveProbe!: (caps: RemoteAiCapabilities) => void;
    backend.capabilities.mockImplementationOnce(
      () =>
        new Promise<RemoteAiCapabilities>((res) => {
          resolveProbe = res;
        }),
    );

    await fireEvent.click(pairedTestButton(container));
    await waitFor(() => expect(resolveProbe).toBeTypeOf('function'));

    // Meanwhile, user edits Host to localhost and it commits.
    const omlxHost = container.querySelector('#omlx-host') as HTMLInputElement;
    omlxHost.value = 'localhost';
    await fireEvent.change(omlxHost);
    await waitFor(() => expect(screen.queryByText(/Clinic Mac · Connected/)).toBeNull());

    // Now the older paired probe resolves — must be discarded, never showing ✓ Connected.
    resolveProbe(pairedDoc());
    await settle();
    expect(screen.queryByText(/✓ Connected/)).toBeNull();
    expect(screen.queryByText(/Clinic Mac · Connected/)).toBeNull();
  });

  it('older Refresh resolving late never retires a newer Test Connection result', async () => {
    const { container } = render(AiRemoteSection);
    await screen.findByText(/Clinic Mac · Connected/);

    let resolveRefresh!: (caps: RemoteAiCapabilities) => void;
    backend.capabilities.mockImplementationOnce(
      () =>
        new Promise<RemoteAiCapabilities>((res) => {
          resolveRefresh = res;
        }),
    );
    await fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));
    await waitFor(() => expect(resolveRefresh).toBeTypeOf('function'));

    // Newer Test Connection supersedes Refresh and succeeds.
    await fireEvent.click(pairedTestButton(container));
    await waitFor(() => expect(screen.getByText(/✓ Connected/)).toBeTruthy());

    // Older Refresh resolves late — must NOT clear ✓ Connected.
    resolveRefresh(pairedDoc());
    await settle();
    expect(screen.getByText(/✓ Connected/)).toBeTruthy();
  });

  it('saving a custom API key drops paired ownership even when reinitProviders() fails', async () => {
    backend.apiKeys.omlx_api_key = PAIRED_BEARER;
    vi.mocked(reinitProviders).mockRejectedValueOnce(new Error('rebuild exploded'));

    const { container } = render(AiRemoteSection);
    await screen.findByText(/Clinic Mac · Connected/);
    await waitFor(() =>
      expect((container.querySelector('#omlx-api-key') as HTMLInputElement).value).toBe(
        PAIRED_BEARER,
      ),
    );

    const manual = screen.getByText('Manual server configuration').closest('details')!;
    manual.open = true;
    const omlxSection = within(manual).getByText('oMLX Server').closest('details')!;
    await fireEvent.input(container.querySelector('#omlx-api-key')!, {
      target: { value: 'custom-user-key' },
    });
    await fireEvent.click(within(omlxSection).getByRole('button', { name: 'Save key' }));

    // Even though reinitProviders() failed, ownership rediscovery ran and dropped paired card.
    await waitFor(() => expect(screen.queryByText(/Clinic Mac · Connected/)).toBeNull());
    expect(backend.apiKeys.omlx_api_key).toBe('custom-user-key');
  });

  it('no-op bearer re-save keeps paired ownership and scopedObservation across a failed Refresh', async () => {
    backend.apiKeys.omlx_api_key = PAIRED_BEARER;
    const { container } = render(AiRemoteSection);
    await screen.findByText(/Clinic Mac · Connected/);
    await waitFor(() =>
      expect((container.querySelector('#omlx-api-key') as HTMLInputElement).value).toBe(
        PAIRED_BEARER,
      ),
    );

    // First confirm paired Test Connection succeeds (sets ✓ Connected).
    await fireEvent.click(pairedTestButton(container));
    await waitFor(() => expect(screen.getByText(/✓ Connected/)).toBeTruthy());

    // Re-save the exact loaded pairing bearer while the server is transiently down.
    backend.capabilities.mockRejectedValueOnce(new Error('temporary Wi-Fi drop'));
    vi.mocked(listModels).mockRejectedValueOnce(new Error('oMLX unreachable'));

    const manual = screen.getByText('Manual server configuration').closest('details')!;
    manual.open = true;
    const omlxSection = within(manual).getByText('oMLX Server').closest('details')!;
    await fireEvent.click(within(omlxSection).getByRole('button', { name: 'Save key' }));

    // Failed refresh retires stale ✓ Connected and shows danger callout, while
    // preserving scopedObservation so officeServedHint (NOT local Start hint) is shown.
    await waitFor(() => expect(screen.getByText(/temporary Wi-Fi drop/)).toBeTruthy());
    expect(screen.queryByText(/✓ Connected/)).toBeNull();
    expect(
      await screen.findByText(/This provider is served by the office server you are paired with/i),
    ).toBeTruthy();
  });

  it('failed Refresh retires stale ✓ Connected while preserving scopedObservation', async () => {
    const { container } = render(AiRemoteSection);
    await screen.findByText(/Clinic Mac · Connected/);

    await fireEvent.click(pairedTestButton(container));
    await waitFor(() => expect(screen.getByText(/✓ Connected/)).toBeTruthy());

    backend.capabilities.mockRejectedValueOnce(new Error('server rebooting'));
    vi.mocked(listModels).mockRejectedValueOnce(new Error('offline'));
    await fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));

    await waitFor(() => expect(screen.getByText(/server rebooting/)).toBeTruthy());
    expect(screen.queryByText(/✓ Connected/)).toBeNull();
    // Office-served hint preserved because endpointIdentity never changed.
    expect(
      await screen.findByText(/This provider is served by the office server you are paired with/i),
    ).toBeTruthy();
  });

  it('S9-1: discards stale in-flight capability fetch whose credential epoch moved mid-flight and schedules replacement fetch', async () => {
    backend.apiKeys.omlx_api_key = PAIRED_BEARER;
    const { container } = render(AiRemoteSection);
    await screen.findByText(/Clinic Mac · Connected/);
    await waitFor(() =>
      expect((container.querySelector('#omlx-api-key') as HTMLInputElement).value).toBe(
        PAIRED_BEARER,
      ),
    );

    // Hold a Refresh fetch in flight under the OLD credential identity.
    let resolveStale!: (caps: RemoteAiCapabilities) => void;
    backend.capabilities.mockImplementationOnce(
      () =>
        new Promise<RemoteAiCapabilities>((res) => {
          resolveStale = res;
        }),
    );
    await fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));
    await waitFor(() => expect(resolveStale).toBeTypeOf('function'));

    // Mutate the saved key directly so endpointIdentity advances while stale fetch is in flight,
    // holding the replacement save's reload behind a deferred call first to verify S9-1 replacement.
    let resolveReplacement!: (caps: RemoteAiCapabilities) => void;
    let replacementCalls = 0;
    backend.capabilities.mockImplementation(async () => {
      replacementCalls += 1;
      if (replacementCalls === 1) {
        return new Promise<RemoteAiCapabilities>((res) => {
          resolveReplacement = res;
        });
      }
      return MANUAL_DOC;
    });

    // Save custom key (bumps keyIdentity and starts a post-save fetch).
    const manual = screen.getByText('Manual server configuration').closest('details')!;
    manual.open = true;
    const omlxSection = within(manual).getByText('oMLX Server').closest('details')!;
    await fireEvent.input(container.querySelector('#omlx-api-key')!, {
      target: { value: 'new-custom-key' },
    });
    await fireEvent.click(within(omlxSection).getByRole('button', { name: 'Save key' }));

    // Stale fetch from before key change resolves with pairedDoc — MUST be discarded.
    resolveStale(pairedDoc());
    await settle();

    // Now the replacement fetch resolves with MANUAL_DOC — paired card drops cleanly.
    resolveReplacement(MANUAL_DOC);
    await waitFor(() => expect(screen.queryByText(/Clinic Mac · Connected/)).toBeNull());
  });

  it('S9-1 + R8-W1: late baseline reconciliation moving keyIdentity mid-fetch triggers microtask replacement load', async () => {
    // Hold initial omlx_api_key baseline read in flight.
    let resolveBaseline!: (key: string | null) => void;
    vi.mocked(getApiKey).mockImplementation(async (slot) => {
      if (slot === 'omlx_api_key') {
        return new Promise<string | null>((res) => {
          resolveBaseline = res;
        });
      }
      return null;
    });

    const { container } = render(AiRemoteSection);
    await screen.findByText(/Clinic Mac · Connected/);

    // Hold the post-save capability fetch in flight at token T.
    let resolvePostSave!: (caps: RemoteAiCapabilities) => void;
    let callsAfterSave = 0;
    backend.capabilities.mockImplementation(async () => {
      callsAfterSave += 1;
      if (callsAfterSave === 1) {
        return new Promise<RemoteAiCapabilities>((res) => {
          resolvePostSave = res;
        });
      }
      return MANUAL_DOC;
    });

    const manual = screen.getByText('Manual server configuration').closest('details')!;
    manual.open = true;
    const omlxSection = within(manual).getByText('oMLX Server').closest('details')!;
    await fireEvent.input(container.querySelector('#omlx-api-key')!, {
      target: { value: 'custom-key' },
    });
    await fireEvent.click(within(omlxSection).getByRole('button', { name: 'Save key' }));
    await waitFor(() => expect(resolvePostSave).toBeTypeOf('function'));

    // Late baseline resolves BEFORE post-save fetch settles: R8-W1 bumps
    // keyIdentity without bumping fetchToken!
    resolveBaseline(PAIRED_BEARER);
    await settle();

    // Now the stale fetch at token T resolves with pairedDoc: token === fetchToken
    // AND identity !== endpointIdentity → S9-1 discards it and fires microtask replacement!
    resolvePostSave(pairedDoc());
    await waitFor(() => expect(callsAfterSave).toBeGreaterThanOrEqual(2));
    await waitFor(() => expect(screen.queryByText(/Clinic Mac · Connected/)).toBeNull());
  });

  it('rapid provider switches interleaved with capability fetches never strand loading or clear valid ocr_model', async () => {
    const { container } = render(AiRemoteSection);
    await screen.findByText(/Clinic Mac · Connected/);

    // Hold first paired switch (to ollama, which does NOT offer GLM-OCR-bf16) in flight.
    let resolveFirstSwitch!: (cfg: AppConfig) => void;
    backend.usePairedAiProvider.mockImplementationOnce(
      () =>
        new Promise<AppConfig>((res) => {
          resolveFirstSwitch = res;
        }),
    );

    const providerSelect = container.querySelector('#ai-provider') as HTMLSelectElement;
    await fireEvent.change(providerSelect, { target: { value: 'ollama' } });
    await waitFor(() => expect(resolveFirstSwitch).toBeTypeOf('function'));

    // Second switch back to oMLX (where GLM-OCR-bf16 IS valid) supersedes the first.
    backend.usePairedAiProvider.mockResolvedValueOnce({
      ...backend.committed,
      ai_provider: 'omlx',
      ai_model: 'Qwen4-35B-A3B',
      ocr_model: 'GLM-OCR-bf16',
    });
    await fireEvent.change(providerSelect, { target: { value: 'omlx' } });

    // Now the superseded first switch resolves late with ocr_model: null.
    resolveFirstSwitch({
      ...backend.committed,
      ai_provider: 'ollama',
      ai_model: 'qwen3:8b',
      ocr_model: null,
    });
    await settle();

    // Final state belongs to the second switch: oMLX active, valid ocr_model intact, controls unlocked.
    expect(settings.state.ai_provider).toBe('omlx');
    expect(settings.state.ocr_model).toBe('GLM-OCR-bf16');
    expect((container.querySelector('#ai-model') as HTMLSelectElement).disabled).toBe(false);
  });
});
