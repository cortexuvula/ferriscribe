import { describe, it, expect, vi, beforeEach } from 'vitest';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));

import { invoke } from '@tauri-apps/api/core';
import {
  listUserDict,
  addUserDict,
  removeUserDict,
  syncUserDictionary,
  subscribeUserDictionary,
} from './userDictionary';

const invokeMock = vi.mocked(invoke);

beforeEach(() => {
  invokeMock.mockReset();
  invokeMock.mockResolvedValue(undefined);
});

describe('userDictionary api', () => {
  it('listUserDict invokes with no args', async () => {
    invokeMock.mockResolvedValueOnce(['atenolol']);
    await expect(listUserDict()).resolves.toEqual(['atenolol']);
    expect(invokeMock).toHaveBeenCalledWith('user_dict_list');
  });

  it('listUserDict coalesces concurrent in-flight calls into one IPC round-trip', async () => {
    let resolveFirst!: (words: string[]) => void;
    invokeMock.mockReturnValueOnce(
      new Promise<string[]>((resolve) => {
        resolveFirst = resolve;
      }),
    );

    const p1 = listUserDict();
    const p2 = listUserDict();
    expect(invokeMock).toHaveBeenCalledTimes(1);

    resolveFirst(['atenolol', 'metformin']);
    const [r1, r2] = await Promise.all([p1, p2]);
    expect(r1).toEqual(['atenolol', 'metformin']);
    expect(r2).toEqual(['atenolol', 'metformin']);

    // Once settled, a subsequent call starts a fresh IPC request.
    invokeMock.mockResolvedValueOnce(['atenolol', 'lisinopril', 'metformin']);
    const r3 = await listUserDict();
    expect(r3).toEqual(['atenolol', 'lisinopril', 'metformin']);
    expect(invokeMock).toHaveBeenCalledTimes(2);
  });

  it('listUserDict clears in-flight state after rejection so retries work', async () => {
    invokeMock.mockRejectedValueOnce(new Error('db busy'));
    await expect(listUserDict()).rejects.toThrow('db busy');

    invokeMock.mockResolvedValueOnce(['metformin']);
    await expect(listUserDict()).resolves.toEqual(['metformin']);
    expect(invokeMock).toHaveBeenCalledTimes(2);
  });

  it('addUserDict passes word', async () => {
    invokeMock.mockResolvedValueOnce(true);
    await expect(addUserDict('metformin')).resolves.toBe(true);
    expect(invokeMock).toHaveBeenCalledWith('user_dict_add', { word: 'metformin' });
  });

  it('removeUserDict passes word', async () => {
    invokeMock.mockResolvedValueOnce(true);
    await expect(removeUserDict('metformin')).resolves.toBe(true);
    expect(invokeMock).toHaveBeenCalledWith('user_dict_remove', { word: 'metformin' });
  });

  it('syncUserDictionary invokes sync_user_dictionary_cmd', async () => {
    invokeMock.mockResolvedValueOnce(['atenolol']);
    await expect(syncUserDictionary()).resolves.toEqual(['atenolol']);
    expect(invokeMock).toHaveBeenCalledWith('sync_user_dictionary_cmd');
  });

  it('subscribeUserDictionary invokes subscribe_user_dictionary', async () => {
    await expect(subscribeUserDictionary()).resolves.toBeUndefined();
    expect(invokeMock).toHaveBeenCalledWith('subscribe_user_dictionary');
  });
});
