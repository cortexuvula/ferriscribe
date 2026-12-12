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

    expect(mockSetApiKey).toHaveBeenCalledWith('ollama', 'secret-token');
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
});
