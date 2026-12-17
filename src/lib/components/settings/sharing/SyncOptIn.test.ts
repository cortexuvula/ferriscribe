// @vitest-environment jsdom
/**
 * Regression tests for P1-36:
 * - ContentSync.svelte must persist `sync_content = true` BEFORE invoking
 *   `syncContentNow()` and `subscribeContentSync()`, and roll back on error or
 *   when `syncContentNow()` reports `{ disabled: true }` on a client machine.
 * - ConditionChipSync.svelte must await `settings.updateField('sync_condition_chips', true)`
 *   BEFORE invoking `syncConditionChips()`.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor } from '@testing-library/svelte';

const callOrder: string[] = [];

const h = vi.hoisted(() => ({
  settingsState: {
    sync_content: false,
    sync_condition_chips: false,
  },
  updateField: vi.fn(),
  syncContentNow: vi.fn(),
  subscribeContentSync: vi.fn(),
  syncConditionChips: vi.fn(),
  startBackgroundSync: vi.fn(),
  stopBackgroundSync: vi.fn(),
  recordingsSyncNow: vi.fn(),
  recordingsLastSyncError: null as string | null,
  toastError: vi.fn(),
  toastSuccess: vi.fn(),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(async () => () => {}),
}));

vi.mock('../../../stores/settings.svelte', () => ({
  settings: {
    get state() {
      return h.settingsState;
    },
    updateField: (...args: unknown[]) => h.updateField(...args),
  },
}));

vi.mock('../../../api/contentSync', () => ({
  syncContentNow: (...args: unknown[]) => h.syncContentNow(...args),
  subscribeContentSync: (...args: unknown[]) => h.subscribeContentSync(...args),
}));

vi.mock('../../../api/conditions', () => ({
  syncConditionChips: (...args: unknown[]) => h.syncConditionChips(...args),
}));

vi.mock('../../../stores/recordings.svelte', () => ({
  recordings: {
    syncing: false,
    lastSyncedAt: null,
    get lastSyncError() {
      return h.recordingsLastSyncError;
    },
    syncNow: (...args: unknown[]) => h.recordingsSyncNow(...args),
  },
  startBackgroundSync: (...args: unknown[]) => h.startBackgroundSync(...args),
  stopBackgroundSync: (...args: unknown[]) => h.stopBackgroundSync(...args),
}));

vi.mock('../../../stores/toasts.svelte', () => ({
  toasts: {
    error: (...args: unknown[]) => h.toastError(...args),
    success: (...args: unknown[]) => h.toastSuccess(...args),
  },
}));

import ContentSync from './ContentSync.svelte';
import ConditionChipSync from './ConditionChipSync.svelte';

beforeEach(() => {
  vi.clearAllMocks();
  callOrder.length = 0;
  h.settingsState = { sync_content: false, sync_condition_chips: false };
  h.recordingsLastSyncError = null;
  vi.spyOn(console, 'error').mockImplementation(() => {});
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe('P1-36: ContentSync opt-in ordering & rollback', () => {
  it('persists sync_content=true BEFORE calling syncContentNow and subscribeContentSync', async () => {
    h.updateField.mockImplementation(async (key: string, val: boolean) => {
      callOrder.push(`updateField:${key}=${val}`);
      (h.settingsState as Record<string, boolean>)[key] = val;
    });
    h.syncContentNow.mockImplementation(async () => {
      callOrder.push('syncContentNow');
      return { disabled: false, pulled: 1, pushed: 0, merge_conflicts: 0, push_conflicts: 0 };
    });
    h.subscribeContentSync.mockImplementation(async () => {
      callOrder.push('subscribeContentSync');
    });

    render(ContentSync, { visible: true, isServer: false });
    const checkbox = screen.getByRole('checkbox') as HTMLInputElement;
    await fireEvent.click(checkbox);

    await waitFor(() => expect(h.subscribeContentSync).toHaveBeenCalledTimes(1));
    expect(callOrder).toEqual([
      'updateField:sync_content=true',
      'syncContentNow',
      'subscribeContentSync',
    ]);
    expect(h.settingsState.sync_content).toBe(true);
    expect(h.toastError).not.toHaveBeenCalled();
  });

  it('rolls back sync_content to false when syncContentNow returns disabled:true on a client', async () => {
    h.updateField.mockImplementation(async (key: string, val: boolean) => {
      callOrder.push(`updateField:${key}=${val}`);
      (h.settingsState as Record<string, boolean>)[key] = val;
    });
    h.syncContentNow.mockResolvedValue({
      disabled: true,
      pulled: 0,
      pushed: 0,
      merge_conflicts: 0,
      push_conflicts: 0,
    });
    h.subscribeContentSync.mockResolvedValue(undefined);

    render(ContentSync, { visible: true, isServer: false });
    const checkbox = screen.getByRole('checkbox') as HTMLInputElement;
    await fireEvent.click(checkbox);

    await waitFor(() => expect(h.toastError).toHaveBeenCalledTimes(1));
    expect(callOrder).toEqual([
      'updateField:sync_content=true',
      'updateField:sync_content=false',
    ]);
    expect(h.settingsState.sync_content).toBe(false);
    expect(checkbox.checked).toBe(false);
    expect(h.stopBackgroundSync).toHaveBeenCalled();
  });

  it('allows enabling sync_content on the office server (isServer=true) without calling client sync', async () => {
    h.updateField.mockImplementation(async (key: string, val: boolean) => {
      (h.settingsState as Record<string, boolean>)[key] = val;
    });

    render(ContentSync, { visible: true, isServer: true });
    const checkbox = screen.getByRole('checkbox') as HTMLInputElement;
    await fireEvent.click(checkbox);

    await waitFor(() => expect(h.updateField).toHaveBeenCalledWith('sync_content', true));
    expect(h.syncContentNow).not.toHaveBeenCalled();
    expect(h.settingsState.sync_content).toBe(true);
    expect(h.toastError).not.toHaveBeenCalled();
  });
});

describe('P1-36: ConditionChipSync opt-in ordering', () => {
  it('awaits updateField(sync_condition_chips, true) BEFORE calling syncConditionChips()', async () => {
    let releasePersist!: () => void;
    h.updateField.mockImplementation(
      (key: string, val: boolean) =>
        new Promise<void>((resolve) => {
          callOrder.push(`updateField:start:${key}=${val}`);
          releasePersist = () => {
            (h.settingsState as Record<string, boolean>)[key] = val;
            callOrder.push(`updateField:done:${key}=${val}`);
            resolve();
          };
        }),
    );
    h.syncConditionChips.mockImplementation(async () => {
      callOrder.push('syncConditionChips');
    });

    render(ConditionChipSync, { visible: true });
    const checkbox = screen.getByRole('checkbox') as HTMLInputElement;
    await fireEvent.click(checkbox);

    // Must NOT have called syncConditionChips yet while updateField is still pending!
    expect(h.syncConditionChips).not.toHaveBeenCalled();

    releasePersist();
    await waitFor(() => expect(h.syncConditionChips).toHaveBeenCalledTimes(1));
    expect(callOrder).toEqual([
      'updateField:start:sync_condition_chips=true',
      'updateField:done:sync_condition_chips=true',
      'syncConditionChips',
    ]);
  });
});
