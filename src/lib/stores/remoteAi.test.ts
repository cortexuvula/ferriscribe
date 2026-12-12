import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { RemoteAiCapabilities } from '../api/sharing';

const mockGetRemoteAiCapabilities = vi.hoisted(() => vi.fn<() => Promise<RemoteAiCapabilities>>());
const mockPairedConnection = vi.hoisted(() => vi.fn());

const mockSettingsState = vi.hoisted(() => ({
  ai_provider: 'omlx',
  ai_model: 'Qwen4-35B-A3B',
  ocr_model: null as string | null,
  ollama_host: 'localhost',
  lmstudio_host: 'localhost',
  omlx_host: '192.168.1.50',
}));

vi.mock('../api/sharing', () => ({
  getRemoteAiCapabilities: mockGetRemoteAiCapabilities,
  pairedConnection: mockPairedConnection,
}));

vi.mock('./settings.svelte', () => ({
  settings: {
    get state() {
      return mockSettingsState;
    },
    get committedState() {
      return mockSettingsState;
    },
  },
}));

import { buildRemoteAiSnapshot, remoteAi } from './remoteAi.svelte';

function makePairedCaps(overrides: Partial<RemoteAiCapabilities> = {}): RemoteAiCapabilities {
  return {
    paired: true,
    active_uses_paired_server: true,
    uses_paired_server: true,
    legacy_server: false,
    server_label: 'Clinic Mac',
    active_provider: 'omlx',
    default_model: 'Qwen4-35B-A3B',
    default_translation_model: 'qwen3:1.7b',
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
        models: [],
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

describe('remoteAi store', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    remoteAi.reset();
    mockSettingsState.ai_provider = 'omlx';
    mockSettingsState.ai_model = 'Qwen4-35B-A3B';
    mockSettingsState.ocr_model = null;
    mockSettingsState.ollama_host = 'localhost';
    mockSettingsState.lmstudio_host = 'localhost';
    mockSettingsState.omlx_host = '192.168.1.50';
  });

  it('publishes paired capabilities and keeps effectiveOcrModel truthful when ocr_model is null', () => {
    const snapshot = buildRemoteAiSnapshot(makePairedCaps(), mockSettingsState);
    remoteAi.publish(snapshot);

    expect(remoteAi.usesPairedServer).toBe(true);
    expect(remoteAi.serverLabel).toBe('Clinic Mac');
    expect(remoteAi.pairedProviders).toEqual({ ollama: true, lmstudio: false, omlx: true });
    expect(remoteAi.effectiveModel).toBe('Qwen4-35B-A3B');
    expect(remoteAi.ocrMode).toBe('paired');
    expect(remoteAi.effectiveOcrProvider).toBe('omlx');
    // Backend resolves ocr_model == null to client's ai_model (Topology A runtime truth).
    expect(remoteAi.effectiveOcrModel).toBe('Qwen4-35B-A3B');
  });

  it('uses explicit ocr_model when configured', () => {
    mockSettingsState.ocr_model = 'GLM-OCR-bf16';
    remoteAi.publish(buildRemoteAiSnapshot(makePairedCaps(), mockSettingsState));
    expect(remoteAi.effectiveOcrModel).toBe('GLM-OCR-bf16');
  });

  it('classifies unpaired local vs custom remote hosts cleanly', () => {
    const unpaired = makePairedCaps({
      paired: false,
      active_uses_paired_server: false,
      uses_paired_server: false,
      server_label: '',
      providers: [],
    });

    mockSettingsState.ai_provider = 'ollama';
    mockSettingsState.ollama_host = 'localhost';
    const localSnap = buildRemoteAiSnapshot(unpaired, mockSettingsState);
    expect(localSnap.usesPairedServer).toBe(false);
    expect(localSnap.ocrMode).toBe('local');
    expect(localSnap.effectiveOcrProvider).toBe('ollama');

    mockSettingsState.ollama_host = '10.0.0.55';
    const customSnap = buildRemoteAiSnapshot(unpaired, mockSettingsState);
    expect(customSnap.usesPairedServer).toBe(false);
    expect(customSnap.ocrMode).toBe('custom');
    expect(customSnap.effectiveOcrProvider).toBe('custom');
  });

  it('refresh() populates state and falls back to pairedConnection().label when server_label is empty', async () => {
    mockGetRemoteAiCapabilities.mockResolvedValueOnce(makePairedCaps({ server_label: '' }));
    mockPairedConnection.mockResolvedValueOnce({ label: 'Office Studio' });

    await remoteAi.refresh();
    expect(remoteAi.usesPairedServer).toBe(true);
    expect(remoteAi.serverLabel).toBe('Office Studio');
    expect(remoteAi.ocrMode).toBe('paired');
  });

  it('reset() clears state and discards an in-flight refresh()', async () => {
    let resolveCaps!: (caps: RemoteAiCapabilities) => void;
    mockGetRemoteAiCapabilities.mockReturnValueOnce(
      new Promise<RemoteAiCapabilities>((res) => {
        resolveCaps = res;
      }),
    );

    const pending = remoteAi.refresh();
    remoteAi.reset();

    resolveCaps(makePairedCaps());
    await pending;

    expect(remoteAi.usesPairedServer).toBe(false);
    expect(remoteAi.serverLabel).toBe('');
    expect(remoteAi.ocrMode).toBe('');
    expect(remoteAi.effectiveOcrModel).toBe('');
  });

  it('publish() supersedes an older in-flight refresh()', async () => {
    let resolveCaps!: (caps: RemoteAiCapabilities) => void;
    mockGetRemoteAiCapabilities.mockReturnValueOnce(
      new Promise<RemoteAiCapabilities>((res) => {
        resolveCaps = res;
      }),
    );

    const pending = remoteAi.refresh();
    remoteAi.publish({
      usesPairedServer: false,
      serverLabel: '',
      pairedProviders: { ollama: false, lmstudio: false, omlx: false },
      effectiveModel: 'local-model',
      ocrMode: 'local',
      effectiveOcrProvider: 'ollama',
      effectiveOcrModel: 'local-model',
    });

    resolveCaps(makePairedCaps());
    await pending;

    expect(remoteAi.usesPairedServer).toBe(false);
    expect(remoteAi.effectiveModel).toBe('local-model');
    expect(remoteAi.ocrMode).toBe('local');
  });

  it('refresh() swallows errors without clobbering last known state', async () => {
    remoteAi.publish(buildRemoteAiSnapshot(makePairedCaps(), mockSettingsState));
    mockGetRemoteAiCapabilities.mockRejectedValueOnce(new Error('network blip'));

    await remoteAi.refresh();
    expect(remoteAi.usesPairedServer).toBe(true);
    expect(remoteAi.serverLabel).toBe('Clinic Mac');
  });
});
