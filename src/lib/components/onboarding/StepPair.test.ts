// @vitest-environment jsdom
import { cleanup, render, screen, fireEvent, waitFor } from '@testing-library/svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { AppConfig } from '../../types';

const mockInvoke = vi.fn();
const mockPairedConnection = vi.fn();
const mockGetRemoteAiCaps = vi.fn();
const mockGetRemoteSttCaps = vi.fn();
const mockSuggestedLabel = vi.fn();
const mockSettingsLoad = vi.fn();
const mockRemoteAiRefresh = vi.fn();
const mockRemoteAiReset = vi.fn();

const { mockRemoteStt } = vi.hoisted(() => ({
  mockRemoteStt: { effectiveEngine: '' as '' | 'whisper' | 'cohere' },
}));

const mockState: Partial<AppConfig> = {};

function resetMockState(overrides: Partial<AppConfig> = {}) {
  Object.assign(mockState, {
    language: 'en-US',
    ai_provider: 'omlx',
    ai_model: 'qwen3-32b',
    ocr_model: 'GLM-OCR-bf16',
    ...overrides,
  });
}

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args),
}));
vi.mock('../../api/sharing', () => ({
  pairedConnection: () => mockPairedConnection(),
  getRemoteAiCapabilities: () => mockGetRemoteAiCaps(),
  getRemoteSttCapabilities: () => mockGetRemoteSttCaps(),
  suggestedClientLabel: () => mockSuggestedLabel(),
}));
vi.mock('../../stores/settings.svelte', () => ({
  settings: {
    get state() {
      return mockState;
    },
    load: () => mockSettingsLoad(),
  },
}));
vi.mock('../../stores/remoteAi.svelte', () => ({
  remoteAi: {
    refresh: () => mockRemoteAiRefresh(),
    reset: () => mockRemoteAiReset(),
  },
}));
vi.mock('../../stores/remoteStt.svelte', () => ({
  remoteStt: mockRemoteStt,
}));

import StepPair from './StepPair.svelte';

const PAIRED_CONN = {
  lan: '192.168.1.42',
  tailscale: null,
  ports: { ollama: 11435, whisper: 8081, pairing: 11436, lmstudio: null, omlx: 8001, vocab: null },
  label: 'Clinic Mac Studio',
};

describe('StepPair.svelte', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    resetMockState();
    mockRemoteStt.effectiveEngine = '';
    mockPairedConnection.mockResolvedValue(null);
    mockSuggestedLabel.mockResolvedValue('Exam Room Laptop');
    mockSettingsLoad.mockResolvedValue(true);
    mockRemoteAiRefresh.mockResolvedValue(undefined);
    mockGetRemoteAiCaps.mockResolvedValue({
      paired: true,
      active_uses_paired_server: true,
      uses_paired_server: true,
      legacy_server: false,
      server_label: 'Clinic Mac Studio',
      active_provider: 'omlx',
      default_model: 'qwen3-32b',
      providers: [
        {
          id: 'omlx',
          label: 'oMLX',
          available: true,
          active: true,
          running: true,
          owned_by_pairing: true,
          adoptable_from_pairing: false,
          models: [],
        },
      ],
      ocr: { available: true, provider: 'omlx', default_model: 'GLM-OCR-bf16', configured_on_server: true },
    });
    mockGetRemoteSttCaps.mockResolvedValue({
      uses_paired_server: true,
      legacy_server: false,
      active_engine: 'whisper',
      engines: [{ id: 'whisper', label: 'Whisper', model: 'large-v3-turbo', available: true, active: true, running: true }],
    });
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'discover_servers') return Promise.resolve([]);
      if (cmd === 'discover_via_tailscale') return Promise.resolve([]);
      return Promise.resolve(undefined);
    });
  });

  afterEach(() => cleanup());

  it('pairs via inline 6-digit PIN (showing d.host), loads post-pair AI/OCR/STT summary, and advances on Continue', async () => {
    const promptSpy = vi.fn();
    vi.stubGlobal('prompt', promptSpy);

    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'discover_servers') {
        return Promise.resolve([
          {
            instance_name: 'Main Server._ferriscribe._tcp.local.',
            host: 'mac-studio.local',
            addresses: ['192.168.1.42'],
            tailscale_addresses: [],
            ports: { ollama: 11435, whisper: 8081, pairing: 11436, lmstudio: null, omlx: 8001, vocab: null },
            version: '1',
          },
        ]);
      }
      if (cmd === 'discover_via_tailscale') return Promise.resolve([]);
      if (cmd === 'pair_with_server') {
        mockPairedConnection.mockResolvedValue(PAIRED_CONN);
        return Promise.resolve(undefined);
      }
      return Promise.resolve(undefined);
    });

    const onNext = vi.fn();
    try {
      render(StepPair, { onNext, onBack: vi.fn(), onSkip: vi.fn() });

      await waitFor(() => screen.getByText('Main Server'));
      expect(screen.getByText('mac-studio.local')).toBeTruthy();

      await fireEvent.click(screen.getByRole('button', { name: 'Connect' }));
      expect(promptSpy).not.toHaveBeenCalled();

      const pinInput = screen.getByPlaceholderText('123456');
      await fireEvent.input(pinInput, { target: { value: '112233' } });
      await fireEvent.keyDown(pinInput, { key: 'Enter' });

      // Post-pair summary card renders (does NOT auto-unmount before Continue)
      await waitFor(() => screen.getByText('Clinic Mac Studio'));
      expect(onNext).not.toHaveBeenCalled();
      expect(screen.getByText('192.168.1.42')).toBeTruthy();
      expect(screen.getByText('qwen3-32b')).toBeTruthy();
      expect(screen.getByText('GLM-OCR-bf16')).toBeTruthy();
      expect(screen.getByText('Whisper')).toBeTruthy();
      expect(mockRemoteAiRefresh).toHaveBeenCalled();
      expect(mockGetRemoteAiCaps).toHaveBeenCalled();
      expect(mockGetRemoteSttCaps).toHaveBeenCalled();

      await fireEvent.click(screen.getByRole('button', { name: /Continue/i }));
      expect(onNext).toHaveBeenCalledOnce();
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it('handles ferriscribe-pair-url deep links and warns on 0 AI providers & Cohere language conflict', async () => {
    resetMockState({ language: 'auto', ai_provider: 'ollama', ai_model: '', ocr_model: null });
    mockGetRemoteAiCaps.mockResolvedValue({
      paired: true,
      active_uses_paired_server: true,
      uses_paired_server: true,
      legacy_server: false,
      server_label: 'Clinic Server',
      active_provider: '',
      default_model: '',
      providers: [],
      ocr: { available: false, provider: null, default_model: null, configured_on_server: false },
    });
    mockGetRemoteSttCaps.mockResolvedValue({
      uses_paired_server: true,
      legacy_server: false,
      active_engine: 'cohere',
      engines: [{ id: 'cohere', label: 'Cohere Transcribe', model: 'cohere-transcribe-2.0', available: true, active: true, running: true }],
    });
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'discover_servers' || cmd === 'discover_via_tailscale') return Promise.resolve([]);
      if (cmd === 'pair_with_server') {
        mockPairedConnection.mockResolvedValue(PAIRED_CONN);
        return Promise.resolve(undefined);
      }
      return Promise.resolve(undefined);
    });

    render(StepPair, { onNext: vi.fn(), onBack: vi.fn(), onSkip: vi.fn() });
    await waitFor(() => screen.getByLabelText('Pairing URL'));

    window.dispatchEvent(
      new CustomEvent('ferriscribe-pair-url', {
        detail: 'ferriscribe://pair?lan=192.168.1.42&code=654321&pp=11436&op=11435&wp=8081',
      }),
    );

    await waitFor(() => screen.getByText('Clinic Server'));
    const alerts = screen.getAllByRole('alert').map((el) => el.textContent ?? '');
    expect(alerts.some((t) => /No AI providers are currently running/i.test(t))).toBe(true);
    expect(alerts.some((t) => /Cohere Transcribe.*does not support/i.test(t))).toBe(true);
    expect(mockRemoteStt.effectiveEngine).toBe('cohere');
  });

  it('shows already-paired summary on mount with Unpair & switch', async () => {
    mockPairedConnection.mockResolvedValue(PAIRED_CONN);

    render(StepPair, { onNext: vi.fn(), onBack: vi.fn(), onSkip: vi.fn() });
    await waitFor(() => screen.getByRole('button', { name: /Unpair & switch/i }));

    await fireEvent.click(screen.getByRole('button', { name: /Unpair & switch/i }));
    await waitFor(() => expect(mockInvoke).toHaveBeenCalledWith('unpair'));
    expect(mockRemoteAiReset).toHaveBeenCalled();
    await waitFor(() => screen.getByLabelText('Pairing URL'));
  });
});
