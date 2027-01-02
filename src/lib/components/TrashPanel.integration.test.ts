// @vitest-environment jsdom
/**
 * TrashPanel + real RecordingsStore integration tests.
 *
 * Unlike TrashPanel.test.ts (which mocks the store with a plain non-reactive
 * object), these tests mount TrashPanel against the REAL reactive
 * `RecordingsStore` with only the Tauri IPC boundary mocked. This verifies:
 *   - Post-purge `loadTrashed()` failure prunes purged rows, decrements the
 *     visible toolbar count, renders the retryable error state, and disables
 *     all bulk actions (Restore all…, Restore by deletion date…, Purge Now).
 *   - Empty preview (`candidates: [], protectedCount: 0`) triggers a real
 *     `loadTrashed()` refresh and clears stale rows/counts from the UI.
 *   - Background `"recordings-retention-updated"` updates evict purged IDs
 *     and refresh the visible Trash list/counts.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, fireEvent, waitFor, cleanup } from '@testing-library/svelte';
import type { TrashedRecordingSummary } from '../types';

const { mockInvoke } = vi.hoisted(() => ({
  mockInvoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args),
}));

vi.mock('../stores/settings.svelte', () => ({
  settings: { trashRetentionDays: 30 },
}));

import TrashPanel from './TrashPanel.svelte';
import { recordings } from '../stores/recordings.svelte';

function makeTrashed(id: string): TrashedRecordingSummary {
  return {
    id,
    filename: `${id}.wav`,
    patient_name: null,
    duration_seconds: 60,
    created_at: '2026-09-01T10:00:00Z',
    deleted_at: '2026-10-01T12:00:00Z',
  };
}

beforeEach(() => {
  cleanup();
  mockInvoke.mockReset();
  recordings.trashedList = [];
  recordings.trashedTotal = 0;
  recordings.trashedLoading = false;
  recordings.trashedLoadingMore = false;
  recordings.trashedHasMore = false;
  recordings.trashedError = null;
  recordings.trashedLoadMoreError = null;
  recordings.restoring = false;
  recordings.purging = false;
});

afterEach(() => {
  cleanup();
});

describe('TrashPanel + real RecordingsStore integration', () => {
  it('post-purge loadTrashed() failure decrements toolbar count, shows Retry, and disables bulk restore buttons', async () => {
    const errSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    const id1 = '3fa85f64-5717-4562-b3fc-2c963f66afa6';
    const id2 = '0c0f1a2b-3c4d-5e6f-7a8b-9c0d1e2f3a4b';
    recordings.trashedList = [makeTrashed(id1), makeTrashed(id2)];
    recordings.trashedTotal = 2;

    mockInvoke.mockImplementation(async (cmd: string) => {
      switch (cmd) {
        case 'preview_trash_purge':
          return {
            candidates: [{ id: id1, deletedAt: '2026-10-01T12:00:00Z' }],
            protectedCount: 1,
          };
        case 'purge_trash_now':
          return {
            purged: 1,
            protected: 1,
            changed: 0,
            cleanupPending: false,
            cleanupBlocked: false,
            purgedIds: [id1],
          };
        case 'list_trashed_recordings':
          throw new Error('sqlite busy');
        default:
          return null;
      }
    });

    render(TrashPanel);
    expect(screen.getByText('2 recordings in Trash')).toBeTruthy();

    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await fireEvent.click(await screen.findByRole('button', { name: 'Purge 1 recording now' }));

    await waitFor(() => {
      // Toolbar count decremented from 2 -> 1 instead of staying stale at 2.
      expect(screen.getByText('1 recording in Trash')).toBeTruthy();
      expect(screen.getByText("Couldn't load Trash. Try again.")).toBeTruthy();
      // Bulk actions stay disabled while trashedError !== null (wait until purgeBusy clears too).
      expect((screen.getByRole('button', { name: 'Purge Now' }) as HTMLButtonElement).disabled).toBe(true);
    });
    expect(recordings.trashedList.map((r) => r.id)).toEqual([id2]);
    expect((screen.getByRole('button', { name: 'Restore all…' }) as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByRole('button', { name: 'Restore by deletion date…' }) as HTMLButtonElement).disabled).toBe(true);
    errSpy.mockRestore();
  });

  it('empty preview (candidates: [], protectedCount: 0) refreshes Trash and clears stale rows/counts', async () => {
    recordings.trashedList = [makeTrashed('stale-row')];
    recordings.trashedTotal = 1;

    mockInvoke.mockImplementation(async (cmd: string) => {
      switch (cmd) {
        case 'preview_trash_purge':
          return { candidates: [], protectedCount: 0 };
        case 'list_trashed_recordings':
          return { items: [], total: 0 };
        default:
          return null;
      }
    });

    render(TrashPanel);
    expect(screen.getByText('stale-row.wav')).toBeTruthy();
    expect(screen.getByText('1 recording in Trash')).toBeTruthy();

    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));

    await waitFor(() => {
      expect(screen.queryByText('stale-row.wav')).toBeNull();
      expect(screen.getByText('0 recordings in Trash')).toBeTruthy();
      expect(screen.getByText('Trash is empty.')).toBeTruthy();
      const status = screen.getByRole('status');
      expect(status.textContent).toBe('Trash is already empty.');
      expect(status.classList.contains('sr-only')).toBe(false);
    });
  });

  it('handleRetentionUpdated refreshes visible Trash rows/counts after background auto-purge', async () => {
    recordings.trashedList = [makeTrashed('expired-row'), makeTrashed('kept-row')];
    recordings.trashedTotal = 2;

    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'list_trashed_recordings') {
        return { items: [makeTrashed('kept-row')], total: 1 };
      }
      return null;
    });

    render(TrashPanel);
    expect(screen.getByText('expired-row.wav')).toBeTruthy();

    recordings.handleRetentionUpdated({
      purgedCount: 1,
      trashedCount: 0,
      purgedIds: ['expired-row'],
    });

    await waitFor(() => {
      expect(screen.queryByText('expired-row.wav')).toBeNull();
      expect(screen.getByText('kept-row.wav')).toBeTruthy();
      expect(screen.getByText('1 recording in Trash')).toBeTruthy();
    });
  });

  it('M5: concurrent loadTrashed() superseding purgeTrashNow() reload does NOT announce stale pre-purge trashedTotal', async () => {
    const id1 = '3fa85f64-5717-4562-b3fc-2c963f66afa6';
    const id2 = '0c0f1a2b-3c4d-5e6f-7a8b-9c0d1e2f3a4b';
    recordings.trashedList = [makeTrashed(id1), makeTrashed(id2)];
    recordings.trashedTotal = 2;

    let resolvePurgeReload!: (v: { items: TrashedRecordingSummary[]; total: number }) => void;
    let resolveConcurrentReload!: (v: { items: TrashedRecordingSummary[]; total: number }) => void;
    let listCallCount = 0;

    mockInvoke.mockImplementation(async (cmd: string) => {
      switch (cmd) {
        case 'preview_trash_purge':
          return {
            candidates: [
              { id: id1, deletedAt: '2026-10-01T12:00:00Z' },
              { id: id2, deletedAt: '2026-10-01T12:00:00Z' },
            ],
            protectedCount: 0,
          };
        case 'purge_trash_now':
          return {
            purged: 2,
            protected: 0,
            changed: 0,
            cleanupPending: false,
            cleanupBlocked: false,
            purgedIds: [id1, id2],
          };
        case 'list_trashed_recordings':
          listCallCount += 1;
          if (listCallCount === 1) {
            return new Promise((res) => { resolvePurgeReload = res; });
          }
          return new Promise((res) => { resolveConcurrentReload = res; });
        default:
          return null;
      }
    });

    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await fireEvent.click(await screen.findByRole('button', { name: 'Purge 2 recordings now' }));

    // Wait for purgeTrashNow's post-purge loadTrashed() to start.
    await waitFor(() => expect(listCallCount).toBe(1));

    // A concurrent reload (e.g. background retention event) supersedes the purge reload.
    const concurrentPromise = recordings.loadTrashed();
    expect(listCallCount).toBe(2);

    // Purge's superseded reload resolves while recordings.trashedTotal is STILL stale (2).
    resolvePurgeReload({ items: [], total: 0 });
    await waitFor(() =>
      expect(screen.getByRole('status').textContent).toBe('2 recordings permanently deleted.'),
    );
    expect(screen.getByRole('status').textContent).not.toContain('remain in Trash');

    resolveConcurrentReload({ items: [], total: 0 });
    await concurrentPromise;
    expect(recordings.trashedTotal).toBe(0);
  });

  it('M7: emptying Trash via background retention resets showRestoreAll/showRestoreByDate so dialogs do not spontaneously reopen later', async () => {
    recordings.trashedList = [makeTrashed('r1')];
    recordings.trashedTotal = 1;

    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Restore all…' }));
    expect(screen.getByText('Restore all 1 recording from Trash?')).toBeTruthy();

    // Background retention empties Trash while the dialog is open.
    recordings.trashedList = [];
    recordings.trashedTotal = 0;
    await waitFor(() =>
      expect(screen.queryByText('Restore all 1 recording from Trash?')).toBeNull(),
    );

    // Later a new recording enters Trash: the stale dialog MUST NOT spontaneously reopen.
    recordings.trashedList = [makeTrashed('r2')];
    recordings.trashedTotal = 1;
    await new Promise((r) => setTimeout(r, 0));
    expect(screen.queryByText(/Restore all 1 recording from Trash/)).toBeNull();
  });

  it('M7: restoring the LAST Trash recording via RestoreByDateDialog announces completion and focuses the Trash heading', async () => {
    recordings.trashedList = [makeTrashed('last-one')];
    recordings.trashedTotal = 1;

    mockInvoke.mockImplementation(async (cmd: string) => {
      switch (cmd) {
        case 'count_recordings_deleted_between':
          return 1;
        case 'restore_recordings_deleted_between':
          return { count: 1, ids: ['last-one'] };
        case 'list_trashed_recordings':
          return { items: [], total: 0 };
        case 'query_recordings':
          return [];
        case 'count_recordings':
          return 1;
        case 'list_recording_creation_times':
          return [];
        default:
          return null;
      }
    });

    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Restore by deletion date…' }));

    const dateInput = screen.getByLabelText('Deleted on') as HTMLInputElement;
    await fireEvent.input(dateInput, { target: { value: '2026-10-01' } });
    await fireEvent.change(dateInput, { target: { value: '2026-10-01' } });

    const confirmRestore = await screen.findByRole('button', { name: 'Restore 1 recording' });
    await fireEvent.click(confirmRestore);

    await waitFor(() => {
      expect(screen.getByRole('status').textContent).toBe('1 recording restored to Active.');
      expect(recordings.trashedTotal).toBe(0);
    });
    await waitFor(() => {
      expect((document.activeElement as HTMLElement)?.getAttribute('data-trash-heading')).toBe('');
    });
    expect(document.activeElement).not.toBe(document.body);
  });
});
