import { describe, it, expect, vi, beforeEach } from 'vitest';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));

import { invoke } from '@tauri-apps/api/core';
import { renameClient, suggestedClientLabel } from './sharing';
import { getRemoteSttCapabilities, pairedConnection } from './sharing';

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
});
