import { describe, it, expect, vi, beforeEach } from 'vitest';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));

import { invoke } from '@tauri-apps/api/core';
import { renameClient, suggestedClientLabel } from './sharing';
import {
  getRemoteAiCapabilities,
  getRemoteSttCapabilities,
  pairedConnection,
  usePairedAiProvider,
  type RemoteAiCapabilities,
} from './sharing';

const invokeMock = vi.mocked(invoke);

beforeEach(() => {
  invokeMock.mockReset();
});

describe('sharing api', () => {
  it('renameClient passes id and label as camelCase keys', async () => {
    invokeMock.mockResolvedValueOnce(undefined);
    await renameClient(7, 'Dr. Patel — Room 4');
    expect(invokeMock).toHaveBeenCalledWith('rename_client', {
      id: 7,
      label: 'Dr. Patel — Room 4',
    });
  });

  it('renameClient propagates backend errors', async () => {
    invokeMock.mockRejectedValueOnce(new Error('label cannot be empty'));
    await expect(renameClient(7, '   ')).rejects.toThrow('label cannot be empty');
  });

  it('getRemoteSttCapabilities invokes get_remote_stt_capabilities with no arguments', async () => {
    const capabilities = {
      uses_paired_server: true,
      legacy_server: false,
      active_engine: 'whisper',
      engines: [],
    };
    invokeMock.mockResolvedValueOnce(capabilities);
    await expect(getRemoteSttCapabilities()).resolves.toEqual(capabilities);
    expect(invokeMock).toHaveBeenCalledWith('get_remote_stt_capabilities');
  });

  it('pairedConnection resolves to the saved pairing, or null when unpaired', async () => {
    invokeMock.mockResolvedValueOnce(null);
    await expect(pairedConnection()).resolves.toBeNull();
    invokeMock.mockResolvedValueOnce({ label: 'Clinic Mac' });
    await expect(pairedConnection()).resolves.toEqual({ label: 'Clinic Mac' });
    expect(invokeMock).toHaveBeenCalledWith('paired_endpoint');
  });

  it('suggestedClientLabel resolves to the backend string', async () => {
    invokeMock.mockResolvedValueOnce('cortex-mbp');
    await expect(suggestedClientLabel()).resolves.toBe('cortex-mbp');
    expect(invokeMock).toHaveBeenCalledWith('suggested_client_label');
  });

  it('getRemoteAiCapabilities invokes get_remote_ai_capabilities with no arguments', async () => {
    const capabilities: RemoteAiCapabilities = {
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
    };
    invokeMock.mockResolvedValueOnce(capabilities);
    await expect(getRemoteAiCapabilities()).resolves.toEqual(capabilities);
    expect(invokeMock).toHaveBeenCalledWith('get_remote_ai_capabilities');
  });

  it('usePairedAiProvider invokes use_paired_ai_provider with provider, model, and optional ocrModel', async () => {
    const updatedConfig = { ai_provider: 'omlx', ai_model: 'Qwen4-35B-A3B', ocr_model: 'GLM-OCR-bf16' };
    invokeMock.mockResolvedValueOnce(updatedConfig);
    await expect(usePairedAiProvider('omlx', 'Qwen4-35B-A3B', 'GLM-OCR-bf16')).resolves.toEqual(
      updatedConfig,
    );
    expect(invokeMock).toHaveBeenCalledWith('use_paired_ai_provider', {
      provider: 'omlx',
      model: 'Qwen4-35B-A3B',
      ocrModel: 'GLM-OCR-bf16',
    });

    // Omitting ocrModel leaves the key absent so the backend preserves existing ocr_model.
    invokeMock.mockResolvedValueOnce(updatedConfig);
    await usePairedAiProvider('ollama', 'qwen3:8b');
    expect(invokeMock).toHaveBeenLastCalledWith('use_paired_ai_provider', {
      provider: 'ollama',
      model: 'qwen3:8b',
    });

    // Passing ocrModel: null explicitly forwards null so the backend clears ocr_model.
    invokeMock.mockResolvedValueOnce(updatedConfig);
    await usePairedAiProvider('ollama', null, null);
    expect(invokeMock).toHaveBeenLastCalledWith('use_paired_ai_provider', {
      provider: 'ollama',
      model: null,
      ocrModel: null,
    });

    // Passing translationModel forwards it; null explicitly clears translation_model.
    invokeMock.mockResolvedValueOnce(updatedConfig);
    await usePairedAiProvider('ollama', 'qwen3:8b', undefined, 'qwen3:1.7b');
    expect(invokeMock).toHaveBeenLastCalledWith('use_paired_ai_provider', {
      provider: 'ollama',
      model: 'qwen3:8b',
      translationModel: 'qwen3:1.7b',
    });

    invokeMock.mockResolvedValueOnce(updatedConfig);
    await usePairedAiProvider('ollama', 'qwen3:8b', null, null);
    expect(invokeMock).toHaveBeenLastCalledWith('use_paired_ai_provider', {
      provider: 'ollama',
      model: 'qwen3:8b',
      ocrModel: null,
      translationModel: null,
    });
  });
});
