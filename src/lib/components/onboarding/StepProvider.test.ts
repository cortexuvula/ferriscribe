// @vitest-environment jsdom
import { cleanup, render, screen, fireEvent, waitFor } from '@testing-library/svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { AppConfig } from '../../types';

const mockInvoke = vi.fn();
const mockTestLmStudio = vi.fn();
const mockTestOllama = vi.fn();
const mockTestOmlx = vi.fn();
const mockGetApiKey = vi.fn();
const mockSetApiKey = vi.fn();
const mockListModels = vi.fn();
const mockReinitProviders = vi.fn();
const mockPairedConnection = vi.fn();
const mockSettingsSave = vi.fn();
const mockSettingsLoad = vi.fn();
const mockRemoteAiReset = vi.fn();

const mockState: Partial<AppConfig> = {};

function resetMockState(overrides: Partial<AppConfig> = {}) {
  Object.assign(mockState, {
    ai_provider: 'lmstudio',
    ai_model: '',
    ocr_model: null,
    translation_model: null,
    lmstudio_host: 'localhost',
    lmstudio_port: 1234,
    ollama_host: 'localhost',
    ollama_port: 11434,
    omlx_host: 'localhost',
    omlx_port: 8000,
    allow_public_endpoint: false,
    ...overrides,
  });
}

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args),
}));
vi.mock('../../api/settings', () => ({
  testLmStudioConnection: (...args: unknown[]) => mockTestLmStudio(...args),
  testOllamaConnection: (...args: unknown[]) => mockTestOllama(...args),
  testOmlxConnection: (...args: unknown[]) => mockTestOmlx(...args),
  getApiKey: (...args: unknown[]) => mockGetApiKey(...args),
  setApiKey: (...args: unknown[]) => mockSetApiKey(...args),
}));
vi.mock('../../api/chat', () => ({
  listModels: (...args: unknown[]) => mockListModels(...args),
  reinitProviders: (...args: unknown[]) => mockReinitProviders(...args),
}));
vi.mock('../../api/sharing', () => ({
  pairedConnection: () => mockPairedConnection(),
}));
vi.mock('../../stores/settings.svelte', () => ({
  settings: {
    get state() {
      return mockState;
    },
    save: (cfg: AppConfig) => {
      Object.assign(mockState, cfg);
      return mockSettingsSave(cfg);
    },
    load: () => mockSettingsLoad(),
  },
}));
vi.mock('../../stores/remoteAi.svelte', () => ({
  remoteAi: { reset: () => mockRemoteAiReset() },
}));

import StepProvider from './StepProvider.svelte';

describe('StepProvider.svelte', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    resetMockState();
    mockPairedConnection.mockResolvedValue(null);
    mockGetApiKey.mockResolvedValue(null);
    mockSetApiKey.mockResolvedValue(undefined);
    mockTestLmStudio.mockRejectedValue(new Error('Connection refused'));
    mockTestOllama.mockRejectedValue(new Error('Connection refused'));
    mockTestOmlx.mockRejectedValue(new Error('Connection refused'));
    mockListModels.mockResolvedValue([]);
    mockReinitProviders.mockResolvedValue([]);
    mockSettingsSave.mockResolvedValue(undefined);
    mockSettingsLoad.mockResolvedValue(true);
    mockInvoke.mockResolvedValue(undefined);
  });

  afterEach(() => cleanup());

  it('auto-probes localhost defaults, selects reachable provider, filters specialized models, and offers OCR picker', async () => {
    mockTestOllama.mockResolvedValue('Connected — 2 models installed');
    mockListModels.mockResolvedValue([
      { id: 'glm-ocr:latest', name: 'glm-ocr:latest', provider: 'ollama' },
      { id: 'qwen3:8b', name: 'qwen3:8b', provider: 'ollama' },
    ]);

    const onNext = vi.fn();
    render(StepProvider, { onNext, onBack: vi.fn(), onSkip: vi.fn() });

    await waitFor(() => screen.getByLabelText(/Clinical AI model/i));

    // Auto-switched from lmstudio (unreachable) to ollama (reachable)
    const providerSelect = screen.getByLabelText(/^Provider$/i) as HTMLSelectElement;
    expect(providerSelect.value).toBe('ollama');

    // Auto-picked clinical model skipping glm-ocr, and preselected OCR picker
    const aiSelect = screen.getByLabelText(/Clinical AI model/i) as HTMLSelectElement;
    const ocrSelect = screen.getByLabelText(/OCR \/ document model/i) as HTMLSelectElement;
    expect(aiSelect.value).toBe('qwen3:8b');
    expect(ocrSelect.value).toBe('glm-ocr:latest');

    // Test connection displays backend message (with model count) and resets on edit
    await fireEvent.click(screen.getByRole('button', { name: /Test connection/i }));
    await waitFor(() =>
      expect(screen.getByRole('status').textContent).toContain('Connected — 2 models installed'),
    );

    const hostInput = screen.getByLabelText(/^Host$/i);
    await fireEvent.input(hostInput, { target: { value: '127.0.0.1' } });
    expect(screen.queryByText(/Connected — 2 models installed/)).toBeNull();
  });

  it('calls reinitProviders BEFORE listModels on saveAndNext and persists API key + ai_model', async () => {
    const callOrder: string[] = [];
    mockReinitProviders.mockImplementation(async () => {
      callOrder.push('reinitProviders');
      return ['ollama'];
    });
    mockListModels.mockImplementation(async () => {
      callOrder.push('listModels');
      return [
        { id: 'nomic-embed-text', name: 'nomic-embed-text', provider: 'ollama' },
        { id: 'llama3.3:8b', name: 'llama3.3:8b', provider: 'ollama' },
      ];
    });

    const onNext = vi.fn();
    render(StepProvider, { onNext, onBack: vi.fn(), onSkip: vi.fn() });

    await waitFor(() => screen.getByRole('button', { name: /Refresh/i }));

    await fireEvent.change(screen.getByLabelText(/^Provider$/i), { target: { value: 'ollama' } });
    await fireEvent.input(screen.getByLabelText(/API key/i), { target: { value: 'secret-token' } });

    await fireEvent.click(screen.getByRole('button', { name: /Next/i }));
    await waitFor(() => expect(onNext).toHaveBeenCalledOnce());

    expect(mockSetApiKey).toHaveBeenCalledWith('ollama_api_key', 'secret-token');
    expect(callOrder.indexOf('reinitProviders')).toBeGreaterThanOrEqual(0);
    expect(callOrder.indexOf('listModels')).toBeGreaterThan(callOrder.indexOf('reinitProviders'));
    expect(mockState.ai_model).toBe('llama3.3:8b');
  });

  it('validates port range and public host before saving, and displays save errors via role=alert', async () => {
    const onNext = vi.fn();
    render(StepProvider, { onNext, onBack: vi.fn(), onSkip: vi.fn() });
    await waitFor(() => screen.getByRole('button', { name: /Next/i }));

    // Invalid port
    await fireEvent.input(screen.getByLabelText(/^Port$/i), { target: { value: '70000' } });
    await fireEvent.click(screen.getByRole('button', { name: /Next/i }));
    expect(screen.getByRole('alert').textContent).toContain('between 1 and 65535');
    expect(mockSettingsSave).not.toHaveBeenCalled();

    // Public host blocked
    await fireEvent.input(screen.getByLabelText(/^Port$/i), { target: { value: '1234' } });
    await fireEvent.input(screen.getByLabelText(/^Host$/i), { target: { value: 'api.openai.com' } });
    await fireEvent.click(screen.getByRole('button', { name: /Next/i }));
    expect(screen.getAllByRole('alert').some((el) => /public-internet/i.test(el.textContent ?? ''))).toBe(true);
    expect(mockSettingsSave).not.toHaveBeenCalled();

    // Save rejection surfaced cleanly
    await fireEvent.input(screen.getByLabelText(/^Host$/i), { target: { value: 'localhost' } });
    mockSettingsSave.mockRejectedValueOnce(new Error('DB locked'));
    await fireEvent.click(screen.getByRole('button', { name: /Next/i }));
    await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('DB locked'));
    expect(onNext).not.toHaveBeenCalled();
  });

  it('warns on 0 models and specialized-only models', async () => {
    mockTestLmStudio.mockResolvedValue('Connected — 0 models installed');
    mockListModels.mockResolvedValue([]);

    render(StepProvider, { onNext: vi.fn(), onBack: vi.fn(), onSkip: vi.fn() });
    await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('0 models are installed'));

    cleanup();
    mockListModels.mockResolvedValue([{ id: 'glm-ocr', name: 'glm-ocr', provider: 'lmstudio' }]);
    render(StepProvider, { onNext: vi.fn(), onBack: vi.fn(), onSkip: vi.fn() });
    await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('Only specialized models'));
  });

  it('detects orphaned pairing on mount and offers Unpair & use local', async () => {
    mockPairedConnection.mockResolvedValue({
      lan: '192.168.1.90',
      tailscale: null,
      ports: { ollama: 11435, whisper: 8081, pairing: 11436, lmstudio: null, omlx: null, vocab: null },
      label: 'Exam Room',
    });

    render(StepProvider, { onNext: vi.fn(), onBack: vi.fn(), onSkip: vi.fn() });
    await waitFor(() => screen.getByRole('button', { name: /Unpair & use local/i }));

    await fireEvent.click(screen.getByRole('button', { name: /Unpair & use local/i }));
    await waitFor(() => expect(mockInvoke).toHaveBeenCalledWith('unpair'));
    expect(mockSettingsLoad).toHaveBeenCalled();
    expect(mockRemoteAiReset).toHaveBeenCalled();
    expect(screen.queryByRole('button', { name: /Unpair & use local/i })).toBeNull();
  });

  it('loads stored API keys from canonical *_api_key slots and probes each provider with its own key', async () => {
    const stored: Record<string, string> = {
      lmstudio_api_key: 'lm-stored-key',
      ollama_api_key: 'ollama-stored-key',
      omlx_api_key: 'omlx-stored-key',
    };
    mockGetApiKey.mockImplementation(async (slot: string) => stored[slot] ?? null);

    render(StepProvider, { onNext: vi.fn(), onBack: vi.fn(), onSkip: vi.fn() });

    await waitFor(() => expect(mockTestOmlx).toHaveBeenCalled());

    // Exact canonical keychain slot names — never bare provider IDs.
    expect(mockGetApiKey).toHaveBeenCalledWith('lmstudio_api_key');
    expect(mockGetApiKey).toHaveBeenCalledWith('ollama_api_key');
    expect(mockGetApiKey).toHaveBeenCalledWith('omlx_api_key');
    expect(mockGetApiKey).not.toHaveBeenCalledWith('lmstudio');
    expect(mockGetApiKey).not.toHaveBeenCalledWith('ollama');
    expect(mockGetApiKey).not.toHaveBeenCalledWith('omlx');

    // Each localhost probe receives only its own stored key.
    expect(mockTestLmStudio).toHaveBeenCalledWith('localhost', 1234, 'lm-stored-key');
    expect(mockTestOllama).toHaveBeenCalledWith('localhost', 11434, 'ollama-stored-key');
    expect(mockTestOmlx).toHaveBeenCalledWith('localhost', 8000, 'omlx-stored-key');

    // Switching providers shows only that provider's stored key in the input.
    const keyInput = screen.getByLabelText(/API key/i) as HTMLInputElement;
    expect(keyInput.value).toBe('lm-stored-key');

    await fireEvent.change(screen.getByLabelText(/^Provider$/i), { target: { value: 'ollama' } });
    expect(keyInput.value).toBe('ollama-stored-key');

    await fireEvent.change(screen.getByLabelText(/^Provider$/i), { target: { value: 'omlx' } });
    expect(keyInput.value).toBe('omlx-stored-key');
  });

  it.each([
    {
      provider: 'lmstudio' as const,
      slot: 'lmstudio_api_key',
      hostField: 'lmstudio_host',
      portField: 'lmstudio_port',
      host: '192.168.1.10',
      port: 1235,
      key: 'lm-secret-123',
      testMock: () => mockTestLmStudio,
    },
    {
      provider: 'ollama' as const,
      slot: 'ollama_api_key',
      hostField: 'ollama_host',
      portField: 'ollama_port',
      host: '192.168.1.20',
      port: 11435,
      key: 'ollama-secret-456',
      testMock: () => mockTestOllama,
    },
    {
      provider: 'omlx' as const,
      slot: 'omlx_api_key',
      hostField: 'omlx_host',
      portField: 'omlx_port',
      host: '192.168.1.30',
      port: 8001,
      key: 'omlx-secret-789',
      testMock: () => mockTestOmlx,
    },
  ])(
    'tests and persists $provider API key to $slot and writes only $hostField/$portField',
    async ({ provider, slot, hostField, portField, host, port, key, testMock }) => {
      const onNext = vi.fn();
      render(StepProvider, { onNext, onBack: vi.fn(), onSkip: vi.fn() });
      await waitFor(() => expect(mockTestOmlx).toHaveBeenCalled());

      mockTestLmStudio.mockClear();
      mockTestOllama.mockClear();
      mockTestOmlx.mockClear();
      mockSetApiKey.mockClear();
      mockSettingsSave.mockClear();
      testMock().mockResolvedValueOnce('Connected — 1 model installed');
      mockListModels.mockResolvedValue([{ id: 'qwen3:8b', name: 'qwen3:8b', provider }]);

      await fireEvent.change(screen.getByLabelText(/^Provider$/i), { target: { value: provider } });
      await fireEvent.input(screen.getByLabelText(/^Host$/i), { target: { value: host } });
      await fireEvent.input(screen.getByLabelText(/^Port$/i), { target: { value: String(port) } });
      await fireEvent.input(screen.getByLabelText(/API key/i), { target: { value: key } });

      // Test connection verifies with the typed key and persists to the exact *_api_key slot.
      await fireEvent.click(screen.getByRole('button', { name: /Test connection/i }));
      await waitFor(() => expect(mockReinitProviders).toHaveBeenCalled());

      expect(testMock()).toHaveBeenCalledWith(host, port, key);
      expect(mockSetApiKey).toHaveBeenCalledTimes(1);
      expect(mockSetApiKey).toHaveBeenCalledWith(slot, key);
      expect(mockSettingsSave).toHaveBeenCalledWith(
        expect.objectContaining({
          ai_provider: provider,
          [hostField]: host,
          [portField]: port,
        }),
      );

      // Proceeding via Next does not rewrite the already-persisted key or touch other providers.
      mockSetApiKey.mockClear();
      await fireEvent.click(screen.getByRole('button', { name: /Next/i }));
      await waitFor(() => expect(onNext).toHaveBeenCalledOnce());
      expect(mockSetApiKey).not.toHaveBeenCalled();
      expect(mockState.ai_provider).toBe(provider);
      expect(mockState[hostField as keyof AppConfig]).toBe(host);
      expect(mockState[portField as keyof AppConfig]).toBe(port);
    },
  );

  it('switching providers mid-step does not cross-contaminate API keys or overwrite inactive provider hosts/ports', async () => {
    resetMockState({
      lmstudio_host: '192.168.1.50',
      lmstudio_port: 1234,
      ollama_host: '192.168.1.60',
      ollama_port: 11434,
      omlx_host: 'localhost',
      omlx_port: 8000,
    });
    const onNext = vi.fn();
    render(StepProvider, { onNext, onBack: vi.fn(), onSkip: vi.fn() });
    await waitFor(() => expect(mockTestOmlx).toHaveBeenCalled());
    mockSetApiKey.mockClear();
    mockSettingsSave.mockClear();

    // Edit LM Studio draft with a public host and key, but do NOT save.
    await fireEvent.input(screen.getByLabelText(/^Host$/i), { target: { value: 'api.openai.com' } });
    await fireEvent.input(screen.getByLabelText(/^Port$/i), { target: { value: '9999' } });
    await fireEvent.input(screen.getByLabelText(/API key/i), { target: { value: 'abandoned-lm-key' } });

    // Switch to oMLX — input must not carry over the LM Studio key.
    await fireEvent.change(screen.getByLabelText(/^Provider$/i), { target: { value: 'omlx' } });
    const keyInput = screen.getByLabelText(/API key/i) as HTMLInputElement;
    expect(keyInput.value).toBe('');

    await fireEvent.input(screen.getByLabelText(/^Host$/i), { target: { value: '192.168.1.77' } });
    await fireEvent.input(screen.getByLabelText(/^Port$/i), { target: { value: '8088' } });
    await fireEvent.input(keyInput, { target: { value: 'real-omlx-key' } });

    // Briefly visit Ollama (leaving it empty) and switch back to oMLX.
    await fireEvent.change(screen.getByLabelText(/^Provider$/i), { target: { value: 'ollama' } });
    expect(keyInput.value).toBe('');
    await fireEvent.change(screen.getByLabelText(/^Provider$/i), { target: { value: 'omlx' } });
    expect(keyInput.value).toBe('real-omlx-key');

    await fireEvent.click(screen.getByRole('button', { name: /Next/i }));
    await waitFor(() => expect(onNext).toHaveBeenCalledOnce());

    // Only omlx_api_key was written; abandoned LM Studio draft key was NOT written.
    expect(mockSetApiKey).toHaveBeenCalledTimes(1);
    expect(mockSetApiKey).toHaveBeenCalledWith('omlx_api_key', 'real-omlx-key');

    // Only omlx host/port were updated; LM Studio and Ollama saved endpoints stayed intact.
    expect(mockState.ai_provider).toBe('omlx');
    expect(mockState.omlx_host).toBe('192.168.1.77');
    expect(mockState.omlx_port).toBe(8088);
    expect(mockState.lmstudio_host).toBe('192.168.1.50');
    expect(mockState.lmstudio_port).toBe(1234);
    expect(mockState.ollama_host).toBe('192.168.1.60');
    expect(mockState.ollama_port).toBe(11434);
  });

  it('clearing a stored key tests without auth and clears the canonical *_api_key slot, while failed tests never persist keys', async () => {
    mockGetApiKey.mockImplementation(async (slot: string) =>
      slot === 'ollama_api_key' ? 'existing-ollama-key' : null,
    );
    resetMockState({ ai_provider: 'ollama' });

    render(StepProvider, { onNext: vi.fn(), onBack: vi.fn(), onSkip: vi.fn() });
    await waitFor(() => expect(mockTestOllama).toHaveBeenCalled());

    const keyInput = screen.getByLabelText(/API key/i) as HTMLInputElement;
    expect(keyInput.value).toBe('existing-ollama-key');

    // A failed test with a newly entered key must NOT persist the rejected key.
    mockTestOllama.mockRejectedValueOnce(new Error('401 Unauthorized'));
    mockSetApiKey.mockClear();
    await fireEvent.input(keyInput, { target: { value: 'bad-key' } });
    await fireEvent.click(screen.getByRole('button', { name: /Test connection/i }));
    await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('401 Unauthorized'));
    expect(mockSetApiKey).not.toHaveBeenCalled();

    // Clearing the input to blank must NOT fall back to the old stored key, and on success clears ollama_api_key.
    mockGetApiKey.mockClear();
    mockTestOllama.mockClear();
    mockTestOllama.mockResolvedValueOnce('Connected');
    await fireEvent.input(keyInput, { target: { value: '' } });
    await fireEvent.click(screen.getByRole('button', { name: /Test connection/i }));
    await waitFor(() => expect(mockSetApiKey).toHaveBeenCalledWith('ollama_api_key', ''));

    expect(mockGetApiKey).not.toHaveBeenCalled();
    expect(mockTestOllama).toHaveBeenCalledWith('localhost', 11434, null);
  });

  it('falls back to canonical *_api_key slot during runTest when initial mount load missed the keychain', async () => {
    mockGetApiKey
      .mockRejectedValueOnce(new Error('keychain locked'))
      .mockRejectedValueOnce(new Error('keychain locked'))
      .mockRejectedValueOnce(new Error('keychain locked'))
      .mockResolvedValueOnce('unlocked-omlx-key');

    render(StepProvider, { onNext: vi.fn(), onBack: vi.fn(), onSkip: vi.fn() });
    await waitFor(() => expect(mockTestOmlx).toHaveBeenCalled());

    mockGetApiKey.mockClear();
    mockTestOmlx.mockClear();
    mockTestOmlx.mockResolvedValueOnce('Connected');

    await fireEvent.change(screen.getByLabelText(/^Provider$/i), { target: { value: 'omlx' } });
    await fireEvent.click(screen.getByRole('button', { name: /Test connection/i }));
    await waitFor(() => expect(mockTestOmlx).toHaveBeenCalledWith('localhost', 8000, 'unlocked-omlx-key'));

    expect(mockGetApiKey).toHaveBeenCalledWith('omlx_api_key');
    expect(mockGetApiKey).not.toHaveBeenCalledWith('omlx');
  });

  it('does not let in-flight auto-probe hijack provider selection after user starts typing a key', async () => {
    let resolveOllama!: (v: string) => void;
    mockTestOllama.mockImplementationOnce(
      () =>
        new Promise<string>((resolve) => {
          resolveOllama = resolve;
        }),
    );

    const onNext = vi.fn();
    render(StepProvider, { onNext, onBack: vi.fn(), onSkip: vi.fn() });

    // While localhost probe is still pending, user enters an LM Studio API key.
    await waitFor(() => expect(mockTestOllama).toHaveBeenCalled());
    await fireEvent.input(screen.getByLabelText(/API key/i), { target: { value: 'my-lm-key' } });

    // Now Ollama reports reachable on localhost — provider must stay on LM Studio.
    resolveOllama('Connected');
    await waitFor(() => expect(screen.getByText(/Detected locally:/i)).toBeTruthy());

    const providerSelect = screen.getByLabelText(/^Provider$/i) as HTMLSelectElement;
    expect(providerSelect.value).toBe('lmstudio');

    await fireEvent.click(screen.getByRole('button', { name: /Next/i }));
    await waitFor(() => expect(onNext).toHaveBeenCalledOnce());
    expect(mockSetApiKey).toHaveBeenCalledWith('lmstudio_api_key', 'my-lm-key');
  });

  it('clears stale pairing bearer keys and reloads canonical keychain slots after Unpair & use local', async () => {
    mockPairedConnection.mockResolvedValue({
      lan: '192.168.1.90',
      tailscale: null,
      ports: { ollama: 11435, whisper: 8081, pairing: 11436, lmstudio: null, omlx: null, vocab: null },
      label: 'Exam Room',
    });

    // While paired, keychain holds the pairing bearer token for every slot.
    let unpaired = false;
    mockGetApiKey.mockImplementation(async (slot: string) => {
      if (!unpaired) return 'stale-pairing-bearer';
      // After unpair: pairing tokens cleared, custom oMLX key preserved.
      return slot === 'omlx_api_key' ? 'custom-local-omlx-key' : null;
    });
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'unpair') {
        unpaired = true;
      }
    });

    render(StepProvider, { onNext: vi.fn(), onBack: vi.fn(), onSkip: vi.fn() });
    await waitFor(() => screen.getByRole('button', { name: /Unpair & use local/i }));

    const keyInput = screen.getByLabelText(/API key/i) as HTMLInputElement;
    await waitFor(() => expect(keyInput.value).toBe('stale-pairing-bearer'));

    await fireEvent.click(screen.getByRole('button', { name: /Unpair & use local/i }));
    await waitFor(() => expect(mockTestOmlx).toHaveBeenCalled());

    // Cleared pairing tokens must never linger in the input or get sent to localhost probes.
    expect(keyInput.value).toBe('');
    expect(mockTestLmStudio).toHaveBeenCalledWith('localhost', 1234, null);
    expect(mockTestOllama).toHaveBeenCalledWith('localhost', 11434, null);
    expect(mockTestOmlx).toHaveBeenCalledWith('localhost', 8000, 'custom-local-omlx-key');
  });
});
