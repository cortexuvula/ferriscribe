// @vitest-environment jsdom
import { cleanup, render, screen, fireEvent, waitFor } from '@testing-library/svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { AppConfig } from '../../types';

const mockListWhisper = vi.fn();
const mockListCohere = vi.fn();
const mockDownloadModel = vi.fn();
const mockCancelDownload = vi.fn();
const mockReinitProviders = vi.fn();
const mockSettingsSave = vi.fn();
const mockListen = vi.fn();

const mockState: Partial<AppConfig> = {};

function resetMockState(overrides: Partial<AppConfig> = {}) {
  Object.assign(mockState, {
    language: 'en-US',
    stt_mode: 'remote',
    local_stt_engine: 'whisper',
    whisper_model: 'large-v3-turbo',
    cohere_model: 'cohere-transcribe-2.0',
    ...overrides,
  });
}

vi.mock('@tauri-apps/api/event', () => ({
  listen: (...args: unknown[]) => mockListen(...args),
}));
vi.mock('../../api/models', () => ({
  listWhisperModels: () => mockListWhisper(),
  listCohereModels: () => mockListCohere(),
  downloadModel: (...args: unknown[]) => mockDownloadModel(...args),
  cancelModelDownload: (...args: unknown[]) => mockCancelDownload(...args),
}));
vi.mock('../../api/chat', () => ({
  reinitProviders: () => mockReinitProviders(),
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
  },
}));

import StepModel from './StepModel.svelte';

const WHISPER_MODELS = [
  {
    id: 'large-v3-turbo',
    filename: 'ggml-large-v3-turbo.bin',
    size_bytes: 1624 * 1024 * 1024,
    download_url: 'https://example.invalid/large',
    description: 'Most accurate',
    downloaded: false,
  },
  {
    id: 'base',
    filename: 'ggml-base.bin',
    size_bytes: 142 * 1024 * 1024,
    download_url: 'https://example.invalid/base',
    description: 'Fast',
    downloaded: true,
  },
];

const COHERE_MODELS = [
  {
    id: 'cohere-runtime-v2.0.0',
    filename: 'runtime.tar.gz',
    size_bytes: 180 * 1024 * 1024,
    download_url: 'https://example.invalid/runtime',
    description: 'Runtime',
    downloaded: true,
  },
  {
    id: 'cohere-transcribe-2.0',
    filename: 'cohere.onnx',
    size_bytes: 1500 * 1024 * 1024,
    download_url: 'https://example.invalid/cohere',
    description: 'Verbatim medical dictation',
    downloaded: true,
  },
];

describe('StepModel.svelte', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    resetMockState();
    mockListen.mockResolvedValue(() => {});
    mockListWhisper.mockResolvedValue(WHISPER_MODELS);
    mockListCohere.mockResolvedValue(COHERE_MODELS);
    mockDownloadModel.mockResolvedValue(undefined);
    mockCancelDownload.mockResolvedValue(true);
    mockReinitProviders.mockResolvedValue([]);
    mockSettingsSave.mockResolvedValue(undefined);
  });

  afterEach(() => cleanup());

  it('formats sizes >= 1000 MB as GB, warns on undownloaded Next, and resets stt_mode to local on save', async () => {
    const onNext = vi.fn();
    render(StepModel, { onNext, onBack: vi.fn(), onSkip: vi.fn() });

    await waitFor(() => screen.getByText('1.6 GB'));

    // First click on Next with undownloaded model warns instead of advancing
    await fireEvent.click(screen.getByRole('button', { name: /Next/i }));
    expect(screen.getByRole('alert').textContent).toContain("isn't downloaded yet");
    expect(onNext).not.toHaveBeenCalled();

    // Second click ("Continue anyway →") saves with stt_mode='local' and advances
    await fireEvent.click(screen.getByRole('button', { name: /Continue anyway/i }));
    await waitFor(() => expect(onNext).toHaveBeenCalledOnce());
    expect(mockSettingsSave).toHaveBeenCalledWith(
      expect.objectContaining({
        stt_mode: 'local',
        local_stt_engine: 'whisper',
        whisper_model: 'large-v3-turbo',
      }),
    );
  });

  it('shows loadError + Retry when listing fails', async () => {
    mockListWhisper.mockRejectedValueOnce(new Error('Disk error'));
    render(StepModel, { onNext: vi.fn(), onBack: vi.fn(), onSkip: vi.fn() });

    await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('Disk error'));

    mockListWhisper.mockResolvedValueOnce(WHISPER_MODELS);
    await fireEvent.click(screen.getByRole('button', { name: /Retry/i }));
    await waitFor(() => screen.getByLabelText(/Whisper model/i));
  });

  it('locks select/engine/Skip during download, supports Cancel via cancelModelDownload, and surfaces download errors', async () => {
    let rejectDownload: ((err: Error) => void) | undefined;
    mockDownloadModel.mockImplementationOnce(
      () => new Promise((_resolve, reject) => { rejectDownload = reject; }),
    );

    render(StepModel, { onNext: vi.fn(), onBack: vi.fn(), onSkip: vi.fn() });
    await waitFor(() => screen.getByRole('button', { name: 'Download' }));

    await fireEvent.click(screen.getByRole('button', { name: 'Download' }));

    expect((screen.getByLabelText(/Whisper model/i) as HTMLSelectElement).disabled).toBe(true);
    expect((screen.getByRole('button', { name: /Skip for now/i }) as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByRole('button', { name: /Back/i }) as HTMLButtonElement).disabled).toBe(true);

    // Click Cancel calls cancelModelDownload
    await fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    expect(mockCancelDownload).toHaveBeenCalledWith('large-v3-turbo');

    rejectDownload?.(new Error('Cancelled'));
    await waitFor(() => expect(screen.getByRole('status').textContent).toContain('Download cancelled'));

    // Non-cancelled download failure surfaces inline alert
    mockDownloadModel.mockRejectedValueOnce(new Error('Network offline'));
    await fireEvent.click(screen.getByRole('button', { name: 'Download' }));
    await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('Network offline'));
  });

  it('supports switching to Cohere when language is supported and blocks Cohere when language is Auto-detect', async () => {
    // Supported language (en-US) → Cohere works
    const onNext = vi.fn();
    render(StepModel, { onNext, onBack: vi.fn(), onSkip: vi.fn() });
    await waitFor(() => screen.getByLabelText(/Whisper model/i));

    const cohereRadio = screen.getByRole('radio', { name: /Cohere Transcribe/i }) as HTMLButtonElement;
    expect(cohereRadio.disabled).toBe(false);

    await fireEvent.click(cohereRadio);
    await waitFor(() => screen.getByLabelText(/Cohere model/i));
    expect(screen.getByText(/Required Cohere runtime/i)).toBeTruthy();

    await fireEvent.click(screen.getByRole('button', { name: /Next/i }));
    await waitFor(() => expect(onNext).toHaveBeenCalledOnce());
    expect(mockSettingsSave).toHaveBeenCalledWith(
      expect.objectContaining({
        stt_mode: 'local',
        local_stt_engine: 'cohere',
        cohere_model: 'cohere-transcribe-2.0',
      }),
    );

    // Unsupported language (auto) → Cohere disabled with warning
    cleanup();
    resetMockState({ language: 'auto' });
    render(StepModel, { onNext: vi.fn(), onBack: vi.fn(), onSkip: vi.fn() });
    await waitFor(() => screen.getByLabelText(/Whisper model/i));
    expect((screen.getByRole('radio', { name: /Cohere Transcribe/i }) as HTMLButtonElement).disabled).toBe(true);
    expect(screen.getByRole('status').textContent).toMatch(/Auto-detect and Hindi are\s+unavailable/i);
  });
});
