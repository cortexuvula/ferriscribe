import { invoke } from '@tauri-apps/api/core';

let inFlightList: Promise<string[]> | null = null;

/**
 * List active user-dictionary words. Concurrent calls share a single in-flight
 * IPC round-trip so simultaneous consumers (spellchecker, settings, dialog) do
 * not trigger duplicate SQLite queries or remote `/sync-full` requests.
 */
export function listUserDict(): Promise<string[]> {
  if (inFlightList) return inFlightList;
  const pending = invoke<string[]>('user_dict_list').finally(() => {
    if (inFlightList === pending) inFlightList = null;
  });
  inFlightList = pending;
  return pending;
}

export async function addUserDict(word: string): Promise<boolean> {
  return invoke('user_dict_add', { word });
}

export async function removeUserDict(word: string): Promise<boolean> {
  return invoke('user_dict_remove', { word });
}

/** Manual full bidirectional dictionary sync. Returns the active word list. */
export async function syncUserDictionary(): Promise<string[]> {
  return invoke('sync_user_dictionary_cmd');
}

/** Subscribe to SSE user-dictionary change notifications from the server. */
export async function subscribeUserDictionary(): Promise<void> {
  await invoke('subscribe_user_dictionary');
}
