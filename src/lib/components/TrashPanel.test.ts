// @vitest-environment jsdom
/**
 * TrashPanel — the Trash view surface.
 *
 * The store (../stores/recordings.svelte) is mocked with a plain object we
 * mutate per test; TrashPanel reads it directly. Facts pinned:
 *   - Persistent effective-window explanation line is always rendered.
 *   - Authoritative "N recordings in Trash" toolbar count (from
 *     trashedTotal, not the loaded page).
 *   - Four states: loading ("Loading Trash…"), error ("Couldn't load Trash.
 *     Try again." + Retry — NEVER an empty-trash message), empty ("Trash is
 *     empty." + hint), search-empty ("No recordings in Trash match your
 *     search." + Clear search).
 *   - Filtered view shows "N matches · M in Trash" with the authoritative M.
 *   - ONE polite role="status" region (result announcements), plus a
 *     focusable Trash heading (focus fallback for vanished rows).
 *   - Per-row restore calls store.restoreTrashed([id]) and announces.
 *   - Restore-failure toasts are SANITIZED (PHI never reaches the glass):
 *     generic value for raw backend strings, the safe `recording <uuid>`
 *     reference kept when the message carries one.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, fireEvent, waitFor, cleanup } from '@testing-library/svelte';
import TrashPanel from './TrashPanel.svelte';
import type { TrashedRecordingSummary } from '../types';

// ── Store + toasts mocks ───────────────────────────────────────────────────
// vi.mock factories are hoisted above every const, so the store object is
// created inside vi.hoisted and shared through the mocks holder.
const { fakeStore, mockRestoreTrashed, mockLoadTrashed, mockToastsError, mockToastsSuccess, mockPreviewTrashPurge, mockPurgeTrashNow } = vi.hoisted(() => {
  const fakeStore = {
    trashedList: [] as import('../types').TrashedRecordingSummary[],
    trashedTotal: 0,
    trashedLoading: false,
    trashedLoadingMore: false,
    trashedHasMore: false,
    trashedError: null as string | null,
    trashedLoadMoreError: null as string | null,
    restoring: false,
    purging: false,
    loadTrashed: vi.fn(),
    loadMoreTrashed: vi.fn(),
    restoreTrashed: vi.fn(),
    restoreAllFromTrash: vi.fn(),
    previewTrashPurge: vi.fn(),
    purgeTrashNow: vi.fn(),
  };
  return {
    fakeStore,
    mockRestoreTrashed: fakeStore.restoreTrashed,
    mockLoadTrashed: fakeStore.loadTrashed,
    mockToastsError: vi.fn(),
    mockToastsSuccess: vi.fn(),
    mockPreviewTrashPurge: fakeStore.previewTrashPurge,
    mockPurgeTrashNow: fakeStore.purgeTrashNow,
  };
});

/// Deferred-promise helper for busy-state phase tests.
function deferred<T>() {
  let resolve!: (v: T) => void;
  const promise = new Promise<T>((res) => {
    resolve = res;
  });
  return { promise, resolve };
}

function makeTrashed(id: string, deletedAt = '2026-10-01T12:00:00Z'): TrashedRecordingSummary {
  return {
    id,
    filename: `${id}.wav`,
    patient_name: null,
    duration_seconds: 60,
    created_at: '2026-09-01T10:00:00Z',
    deleted_at: deletedAt,
  };
}

vi.mock('../stores/recordings.svelte', () => ({ recordings: fakeStore }));
const fakeSettings = vi.hoisted(() => ({ trashRetentionDays: 30 }));
vi.mock('../stores/settings.svelte', () => ({ settings: fakeSettings }));
vi.mock('../stores/toasts.svelte', () => ({
  toasts: { add: vi.fn(), error: mockToastsError, success: mockToastsSuccess, dismiss: vi.fn() },
}));

beforeEach(() => {
  cleanup();
  vi.clearAllMocks();
  mockLoadTrashed.mockReset();
  mockRestoreTrashed.mockReset();
  fakeStore.restoreAllFromTrash.mockReset();
  mockPreviewTrashPurge.mockReset();
  mockPurgeTrashNow.mockReset();
  fakeSettings.trashRetentionDays = 30;
  fakeStore.trashedList = [];
  fakeStore.trashedTotal = 0;
  fakeStore.trashedLoading = false;
  fakeStore.trashedLoadingMore = false;
  fakeStore.trashedHasMore = false;
  fakeStore.trashedError = null;
  fakeStore.trashedLoadMoreError = null;
  fakeStore.restoring = false;
  fakeStore.purging = false;
});

describe('TrashPanel — states', () => {
  afterEach(() => { cleanup(); vi.useRealTimers(); });

  it('uses the effective backend window in explanatory copy and rows', () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date('2026-10-06T12:00:00Z'));
    fakeSettings.trashRetentionDays = 7;
    fakeStore.trashedTotal = 1;
    fakeStore.trashedList = [makeTrashed('a', '2026-10-01T12:00:00Z')];
    render(TrashPanel);
    expect(screen.getByText(/Recordings can be restored for 7 days in Trash/)).toBeTruthy();
    expect(screen.getByText(/2 days until eligible for permanent deletion/)).toBeTruthy();
  });

  it('refreshes the countdown while mounted and stops the clock on close', async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date('2026-10-06T12:00:00Z'));
    fakeStore.trashedTotal = 1;
    fakeStore.trashedList = [makeTrashed('a', '2026-09-06T12:01:00Z')];
    const { unmount } = render(TrashPanel);
    expect(screen.getByText(/Less than 1 day until eligible for permanent deletion/)).toBeTruthy();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(screen.getByText('Pending permanent deletion')).toBeTruthy();
    unmount();
    expect(vi.getTimerCount()).toBe(0);
  });

  it('always shows the persistent 30-day explanation', () => {
    render(TrashPanel);
    expect(
      screen.getByText(
        'Recordings can be restored for 30 days in Trash. After that, cleanup permanently deletes their audio, transcripts, SOAP notes and generated documents.',
      ),
    ).toBeTruthy();
  });

  it('loading state renders "Loading Trash…"', () => {
    fakeStore.trashedLoading = true;
    render(TrashPanel);
    expect(screen.getByText('Loading Trash…')).toBeTruthy();
  });

  it('error state renders the retry copy + Retry — never an empty-trash look', () => {
    fakeStore.trashedError = 'db locked';
    render(TrashPanel);
    expect(screen.getByText("Couldn't load Trash. Try again.")).toBeTruthy();
    expect(screen.queryByText('Trash is empty.')).toBeNull();
    expect(screen.getByRole('button', { name: 'Retry' })).toBeTruthy();
  });

  it('Retry re-invokes loadTrashed', async () => {
    fakeStore.trashedError = 'db locked';
    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    expect(mockLoadTrashed).toHaveBeenCalled();
  });

  it('empty state renders the empty copy + hint', () => {
    render(TrashPanel);
    expect(screen.getByText('Trash is empty.')).toBeTruthy();
    expect(
      screen.getByText(
        'Recordings are eligible for permanent deletion after 30 days in Trash.',
      ),
    ).toBeTruthy();
  });

  it('shows the authoritative total in the toolbar, independent of the loaded page', () => {
    fakeStore.trashedList = [makeTrashed('a'), makeTrashed('b')];
    fakeStore.trashedTotal = 57; // more than loaded
    render(TrashPanel);
    expect(screen.getByText('57 recordings in Trash')).toBeTruthy();
  });
});

describe('TrashPanel — search', () => {
  it('search-empty state shows the match-less copy + Clear search', async () => {
    fakeStore.trashedList = [makeTrashed('alpha-visit')];
    fakeStore.trashedTotal = 1;
    render(TrashPanel);

    const input = screen.getByLabelText('Search Trash');
    await fireEvent.input(input, { target: { value: 'zzz-no-match' } });
    // SearchBar debounces 300 ms.
    await new Promise((r) => setTimeout(r, 400));

    expect(screen.getByText('No recordings in Trash match your search.')).toBeTruthy();
    await fireEvent.click(screen.getByRole('button', { name: 'Clear search' }));
    expect((screen.getByLabelText('Search Trash') as HTMLInputElement).value).toBe('');
  });

  it('filtered view shows "N matches · M in Trash" with the authoritative M', async () => {
    fakeStore.trashedList = [makeTrashed('alpha'), makeTrashed('beta')];
    fakeStore.trashedTotal = 9;
    render(TrashPanel);

    await fireEvent.input(screen.getByLabelText('Search Trash'), {
      target: { value: 'alpha' },
    });
    await new Promise((r) => setTimeout(r, 400));

    expect(screen.getByText('1 match · 9 in Trash')).toBeTruthy();
    // The non-matching row is hidden.
    expect(screen.queryByText('beta.wav')).toBeNull();
    expect(screen.getByText('alpha.wav')).toBeTruthy();
  });

  it('starts with an empty query on mount (no match line)', () => {
    fakeStore.trashedList = [makeTrashed('a')];
    fakeStore.trashedTotal = 1;
    render(TrashPanel);
    expect(screen.queryByText(/matches? ·/)).toBeNull();
    expect((screen.getByLabelText('Search Trash') as HTMLInputElement).value).toBe('');
  });
});

describe('TrashPanel — per-row restore + a11y', () => {
  it('restore button calls store.restoreTrashed([id]) and announces in the ONE status region', async () => {
    fakeStore.trashedList = [makeTrashed('row-a'), makeTrashed('row-b')];
    fakeStore.trashedTotal = 2;
    mockRestoreTrashed.mockResolvedValue(1);
    render(TrashPanel);

    // Exactly ONE polite status region (D9).
    expect(screen.getAllByRole('status')).toHaveLength(1);

    await fireEvent.click(screen.getAllByRole('button', { name: 'Restore' })[0]);
    await waitFor(() =>
      expect(screen.getByRole('status').textContent).toBe('Recording restored to Active.'),
    );
    expect(mockRestoreTrashed).toHaveBeenCalledWith(['row-a']);
  });

  it('moves focus to the NEXT row\u2019s Restore button after the invoking row disappears', async () => {
    fakeStore.trashedList = [makeTrashed('row-a'), makeTrashed('row-b')];
    fakeStore.trashedTotal = 2;
    mockRestoreTrashed.mockImplementation(async () => {
      // The refresh removes the restored row, like the real store would.
      fakeStore.trashedList = [makeTrashed('row-b')];
      return 1;
    });
    render(TrashPanel);

    await fireEvent.click(
      document.querySelector('[data-restore-btn="row-a"]') as HTMLButtonElement,
    );
    await waitFor(() => {
      const focused = document.activeElement as HTMLElement | null;
      expect(focused?.getAttribute('data-restore-btn')).toBe('row-b');
    });
  });

  it('falls back to the Trash heading when the LAST row disappears', async () => {
    fakeStore.trashedList = [makeTrashed('only-row')];
    fakeStore.trashedTotal = 1;
    mockRestoreTrashed.mockImplementation(async () => {
      fakeStore.trashedList = [];
      return 1;
    });
    render(TrashPanel);

    await fireEvent.click(
      document.querySelector('[data-restore-btn="only-row"]') as HTMLButtonElement,
    );
    await waitFor(() => {
      expect((document.activeElement as HTMLElement)?.getAttribute('data-trash-heading')).toBe(
        '',
      );
    });
    expect(document.activeElement).not.toBe(document.body);
  });

  it('load-more renders when the store says more pages exist', () => {
    fakeStore.trashedList = [makeTrashed('a')];
    fakeStore.trashedTotal = 80;
    fakeStore.trashedHasMore = true;
    render(TrashPanel);
    expect(screen.getByRole('button', { name: 'Load more' })).toBeTruthy();
  });
});

describe('TrashPanel — Restore all (D5)', () => {
  it('Restore all… is disabled when Trash is empty', () => {
    render(TrashPanel);
    expect((screen.getByRole('button', { name: 'Restore all…' }) as HTMLButtonElement).disabled)
      .toBe(true);
  });

  it('confirm dialog carries the authoritative N and the all-scope clarification', async () => {
    fakeStore.trashedList = [makeTrashed('a')];
    fakeStore.trashedTotal = 41; // more than the loaded page
    render(TrashPanel);

    await fireEvent.click(screen.getByRole('button', { name: 'Restore all…' }));
    expect(screen.getByText('Restore all 41 recordings from Trash?')).toBeTruthy();
    expect(
      screen.getByText(
        'They will return to Active with their saved audio and documents. This restores every recording in Trash, not just the ones currently listed.',
      ),
    ).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Restore all 41' })).toBeTruthy();
  });

  it('confirming restores via the store and announces the actual count', async () => {
    fakeStore.trashedList = [makeTrashed('a'), makeTrashed('b')];
    fakeStore.trashedTotal = 2;
    fakeStore.restoreAllFromTrash.mockResolvedValueOnce(2);
    render(TrashPanel);

    await fireEvent.click(screen.getByRole('button', { name: 'Restore all…' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Restore all 2' }));
    await waitFor(() =>
      expect(screen.getByRole('status').textContent).toBe('2 recordings restored to Active.'),
    );
    expect(fakeStore.restoreAllFromTrash).toHaveBeenCalledTimes(1);
    // The dialog closes before the await — a double-click hits nothing.
    expect(screen.queryByText('Restore all 2 recordings from Trash?')).toBeNull();
  });
});

describe('TrashPanel — restore-failure toasts are sanitized (PHI)', () => {
  it('per-row failure shows the generic value, never the raw backend message', async () => {
    fakeStore.trashedList = [makeTrashed('row-a')];
    fakeStore.trashedTotal = 1;
    mockRestoreTrashed.mockRejectedValueOnce(
      new Error('failed to open Smith_John_visit.wav'),
    );
    render(TrashPanel);

    await fireEvent.click(screen.getByRole('button', { name: 'Restore' }));
    await waitFor(() =>
      expect(mockToastsError).toHaveBeenCalledWith(
        "Couldn't restore recording: unexpected error",
      ),
    );
    // The raw backend message never reached the glass.
    expect(mockToastsError.mock.calls.flat().join(' ')).not.toContain('Smith');
  });

  it('restore-all failure keeps only the safe recording id reference', async () => {
    fakeStore.trashedList = [makeTrashed('a')];
    fakeStore.trashedTotal = 1;
    fakeStore.restoreAllFromTrash.mockRejectedValueOnce(
      new Error('Not found: recording 3fa85f64-5717-4562-b3fc-2c963f66afa6'),
    );
    render(TrashPanel);

    await fireEvent.click(screen.getByRole('button', { name: 'Restore all…' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Restore all 1' }));
    await waitFor(() =>
      expect(mockToastsError).toHaveBeenCalledWith(
        "Couldn't restore recordings: recording 3fa85f64-5717-4562-b3fc-2c963f66afa6",
      ),
    );
  });
});

// ── Purge Now (manual, exact-set permanent purge) ─────────────────────────
const purgeCandidates = [
  { id: '3fa85f64-5717-4562-b3fc-2c963f66afa6', deletedAt: '2026-11-01T00:00:00+00:00' },
  { id: '0c0f1a2b-3c4d-5e6f-7a8b-9c0d1e2f3a4b', deletedAt: '2026-11-02T00:00:00+00:00' },
];

describe('TrashPanel — Purge Now', () => {
  afterEach(() => { cleanup(); vi.useRealTimers(); });

  it('renders a Purge Now button, disabled when Trash is empty', () => {
    render(TrashPanel);
    const btn = screen.getByRole('button', { name: 'Purge Now' }) as HTMLButtonElement;
    expect(btn.disabled).toBe(true);
  });

  it('is enabled with recordings in Trash, disabled while loading, on load error, and while busy', () => {
    // The store mock is a plain object (not $state), so each disabled
    // variant needs its own render — a rerender cannot recompute the
    // derived disabled expression against mutated plain props.
    fakeStore.trashedTotal = 2;
    render(TrashPanel);
    expect((screen.getByRole('button', { name: 'Purge Now' }) as HTMLButtonElement).disabled)
      .toBe(false);
    cleanup();

    fakeStore.trashedLoading = true;
    render(TrashPanel);
    expect((screen.getByRole('button', { name: 'Purge Now' }) as HTMLButtonElement).disabled)
      .toBe(true);
    cleanup();
    fakeStore.trashedLoading = false;

    fakeStore.trashedError = 'db locked';
    render(TrashPanel);
    expect((screen.getByRole('button', { name: 'Purge Now' }) as HTMLButtonElement).disabled)
      .toBe(true);
    cleanup();
    fakeStore.trashedError = null;

    fakeStore.purging = true;
    render(TrashPanel);
    expect((screen.getByRole('button', { name: 'Purging…' }) as HTMLButtonElement).disabled)
      .toBe(true);
  });

  it('click fetches the backend preview; the dialog count comes from the PREVIEW, not trashedTotal', async () => {
    fakeStore.trashedTotal = 41; // badge says 41…
    mockPreviewTrashPurge.mockResolvedValueOnce({
      candidates: purgeCandidates, // …but only 2 are eligible
      protectedCount: 1,
    });
    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));

    expect(mockPreviewTrashPurge).toHaveBeenCalledTimes(1);
    expect(screen.getByText('Permanently delete all 2 recordings in Trash?')).toBeTruthy();
    // All-scope + irreversibility + content warnings.
    expect(screen.getByText(/including any outside your current search and loaded pages/)).toBeTruthy();
    expect(screen.getByText(/erasing their audio, transcripts, SOAP notes and generated documents forever/)).toBeTruthy();
    expect(screen.getByText(/There is no undo/)).toBeTruthy();
    expect(screen.getByText(/1 recording still encrypting will be kept/)).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Purge 2 recordings now' })).toBeTruthy();
    expect(mockPurgeTrashNow).not.toHaveBeenCalled();
  });

  it('preview failure shows a sanitized toast and NO dialog — no destructive call', async () => {
    fakeStore.trashedTotal = 3;
    mockPreviewTrashPurge.mockRejectedValueOnce(
      new Error('failed to open Smith_John_visit.wav'),
    );
    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));

    await waitFor(() =>
      expect(mockToastsError).toHaveBeenCalledWith(
        "Couldn't load the purge preview: unexpected error",
      ),
    );
    expect(mockToastsError.mock.calls.flat().join(' ')).not.toContain('Smith');
    expect(screen.queryByText(/Permanently delete all/)).toBeNull();
    expect(mockPurgeTrashNow).not.toHaveBeenCalled();
  });

  it('zero eligible candidates: announces, opens NO dialog, never purges', async () => {
    fakeStore.trashedTotal = 2; // both rows mid-encryption
    mockPreviewTrashPurge.mockResolvedValueOnce({ candidates: [], protectedCount: 2 });
    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));

    await waitFor(() =>
      expect(screen.getByRole('status').textContent).toMatch(
        /Nothing in Trash can be purged right now/,
      ),
    );
    expect(screen.queryByText(/Permanently delete all/)).toBeNull();
    expect(mockPurgeTrashNow).not.toHaveBeenCalled();
  });

  it('Cancel closes the dialog with NO purge', async () => {
    fakeStore.trashedTotal = 2;
    mockPreviewTrashPurge.mockResolvedValueOnce({ candidates: purgeCandidates, protectedCount: 0 });
    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    expect(screen.queryByText(/Permanently delete all/)).toBeNull();
    expect(mockPurgeTrashNow).not.toHaveBeenCalled();
  });

  it('confirm purges the FROZEN preview verbatim, closes the dialog first, and announces once', async () => {
    fakeStore.trashedTotal = 2;
    mockPreviewTrashPurge.mockResolvedValueOnce({ candidates: purgeCandidates, protectedCount: 0 });
    mockPurgeTrashNow.mockImplementationOnce(async () => {
      // The refresh empties the view, like the real store does.
      fakeStore.trashedList = [];
      fakeStore.trashedTotal = 0;
      return { purged: 2, protected: 0, changed: 0, cleanupPending: false };
    });
    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Purge 2 recordings now' }));

    // Dialog closes before the await — a double-click hits nothing.
    expect(screen.queryByText(/Permanently delete all/)).toBeNull();
    await waitFor(() =>
      expect(screen.getByRole('status').textContent).toBe(
        '2 recordings permanently deleted.',
      ),
    );
    expect(mockPurgeTrashNow).toHaveBeenCalledWith(purgeCandidates);
    expect(mockPurgeTrashNow).toHaveBeenCalledTimes(1);
    // ONE polite status region (D9) — no double announce, no toast.
    expect(screen.getAllByRole('status')).toHaveLength(1);
    expect(mockToastsError).not.toHaveBeenCalled();
  });

  it('protected rows are reported KEPT — never announced as fully purged', async () => {
    fakeStore.trashedTotal = 2;
    mockPreviewTrashPurge.mockResolvedValueOnce({ candidates: purgeCandidates, protectedCount: 0 });
    mockPurgeTrashNow.mockResolvedValueOnce({ purged: 1, protected: 1, changed: 0, cleanupPending: false });
    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Purge 2 recordings now' }));
    await waitFor(() =>
      expect(screen.getByRole('status').textContent).toContain('1 recording still encrypting was kept'),
    );
  });

  it('purge failure shows a sanitized toast and stays retryable', async () => {
    fakeStore.trashedTotal = 2;
    mockPreviewTrashPurge.mockResolvedValueOnce({ candidates: purgeCandidates, protectedCount: 0 });
    mockPurgeTrashNow.mockRejectedValueOnce(new Error('failed to unlink Smith_John_visit.wav.enc'));
    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Purge 2 recordings now' }));
    await waitFor(() =>
      expect(mockToastsError).toHaveBeenCalledWith("Couldn't purge Trash: unexpected error"),
    );
    expect(mockToastsError.mock.calls.flat().join(' ')).not.toContain('Smith');
    // Button is back and enabled — retry is possible.
    expect((screen.getByRole('button', { name: 'Purge Now' }) as HTMLButtonElement).disabled)
      .toBe(false);
  });

  it('focus moves to the Trash heading after a purge empties the view', async () => {
    fakeStore.trashedTotal = 2;
    mockPreviewTrashPurge.mockResolvedValueOnce({ candidates: purgeCandidates, protectedCount: 0 });
    mockPurgeTrashNow.mockImplementationOnce(async () => {
      fakeStore.trashedList = [];
      fakeStore.trashedTotal = 0;
      return { purged: 2, protected: 0, changed: 0, cleanupPending: false };
    });
    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Purge 2 recordings now' }));
    await waitFor(() => {
      expect((document.activeElement as HTMLElement)?.getAttribute('data-trash-heading')).toBe('');
    });
    expect(document.activeElement).not.toBe(document.body);
  });
});

  it('cleanupPending (durably queued) is announced honestly — never claimed fully removed', async () => {
    fakeStore.trashedTotal = 2;
    mockPreviewTrashPurge.mockResolvedValueOnce({ candidates: purgeCandidates, protectedCount: 0 });
    mockPurgeTrashNow.mockImplementationOnce(async () => {
      // The store's post-purge refresh empties the view (queued audio
      // cleanup does not keep rows in Trash).
      fakeStore.trashedList = [];
      fakeStore.trashedTotal = 0;
      return { purged: 2, protected: 0, changed: 0, cleanupPending: true };
    });
    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Purge 2 recordings now' }));
    await waitFor(() =>
      expect(screen.getByRole('status').textContent).toBe(
        '2 recordings permanently deleted. Some audio cleanup continues in the background.',
      ),
    );
  });

  it('cleanupBlocked (not expected to complete automatically) renders a visible warning alert banner — no automatic-completion promise', async () => {
    fakeStore.trashedTotal = 2;
    mockPreviewTrashPurge.mockResolvedValueOnce({ candidates: purgeCandidates, protectedCount: 0 });
    mockPurgeTrashNow.mockImplementationOnce(async () => {
      fakeStore.trashedList = [];
      fakeStore.trashedTotal = 0;
      return { purged: 2, protected: 0, changed: 0, cleanupPending: true, cleanupBlocked: true };
    });
    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Purge 2 recordings now' }));
    await waitFor(() => {
      const alert = screen.getByRole('alert');
      expect(alert.textContent).toBe(
        '2 recordings permanently deleted. Some audio cleanup continues in the background. Some audio cleanup could not continue automatically and needs attention.',
      );
      expect(alert.classList.contains('sr-only')).toBe(false);
      expect(alert.classList.contains('trash-status--warning')).toBe(true);
    });
  });

  it('completion states the refreshed remaining Trash count; nothing invented when the refresh failed (S1)', async () => {
    // Preview saw 1 protected; 1 more flipped mid-window; after the purge
    // refresh, 2 remain in Trash.
    fakeStore.trashedTotal = 3;
    mockPreviewTrashPurge.mockResolvedValueOnce({
      candidates: [purgeCandidates[0]],
      protectedCount: 1,
    });
    mockPurgeTrashNow.mockImplementationOnce(async () => {
      fakeStore.trashedList = [];
      fakeStore.trashedTotal = 2;
      return { purged: 1, protected: 1, changed: 0, cleanupPending: false };
    });
    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Purge 1 recording now' }));
    await waitFor(() =>
      expect(screen.getByRole('status').textContent).toBe(
        '1 recording permanently deleted. 1 recording still encrypting was kept — try again later. 2 recordings remain in Trash.',
      ),
    );

    // Refresh failure: no count is invented.
    cleanup();
    fakeStore.trashedTotal = 1;
    mockPreviewTrashPurge.mockResolvedValueOnce({
      candidates: [purgeCandidates[0]],
      protectedCount: 0,
    });
    mockPurgeTrashNow.mockImplementationOnce(async () => {
      fakeStore.trashedList = [];
      fakeStore.trashedError = 'db locked'; // the post-purge reload failed
      return { purged: 1, protected: 0, changed: 0, cleanupPending: false };
    });
    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Purge 1 recording now' }));
    await waitFor(() =>
      expect(screen.getByRole('status').textContent).toBe('1 recording permanently deleted.'),
    );
    expect(screen.getByRole('status').textContent).not.toContain('remain in Trash');
  });

  it('busy label distinguishes checking the preview from purging (S3)', async () => {
    fakeStore.trashedTotal = 2;
    const previewGate = deferred<{ candidates: typeof purgeCandidates; protectedCount: number }>();
    mockPreviewTrashPurge.mockReturnValueOnce(previewGate.promise);
    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));

    // Non-destructive phase: neutral "Checking…", button disabled.
    const checking = screen.getByRole('button', { name: 'Checking…' }) as HTMLButtonElement;
    expect(checking.disabled).toBe(true);
    expect(screen.queryByRole('button', { name: 'Purging…' })).toBeNull();

    previewGate.resolve({ candidates: purgeCandidates, protectedCount: 0 });
    await waitFor(() =>
      expect(screen.getByRole('button', { name: 'Purge Now' })).toBeTruthy(),
    );

    // Destructive phase (after consent): "Purging…".
    const purgeGate = deferred<{ purged: number; protected: number; changed: number; cleanupPending: boolean }>();
    mockPurgeTrashNow.mockReturnValueOnce(purgeGate.promise);
    fakeStore.trashedTotal = 2;
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Purge 2 recordings now' }));
    expect((screen.getByRole('button', { name: 'Purging…' }) as HTMLButtonElement).disabled)
      .toBe(true);
    purgeGate.resolve({ purged: 2, protected: 0, changed: 0, cleanupPending: false });
    await waitFor(() =>
      expect(screen.getByRole('button', { name: 'Purge Now' })).toBeTruthy(),
    );
  });

  it('one remaining recording reads "1 recording remains in Trash." (Stage13 T3)', async () => {
    fakeStore.trashedTotal = 3;
    mockPreviewTrashPurge.mockResolvedValueOnce({ candidates: purgeCandidates, protectedCount: 0 });
    mockPurgeTrashNow.mockImplementationOnce(async () => {
      fakeStore.trashedList = [];
      fakeStore.trashedTotal = 1;
      return { purged: 2, protected: 0, changed: 0, cleanupPending: false };
    });
    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Purge 2 recordings now' }));
    await waitFor(() =>
      expect(screen.getByRole('status').textContent).toBe(
        '2 recordings permanently deleted. 1 recording remains in Trash.',
      ),
    );
  });

  it('two or more remaining recordings keep the plural verb (Stage13 T3)', async () => {
    fakeStore.trashedTotal = 3;
    mockPreviewTrashPurge.mockResolvedValueOnce({
      candidates: [purgeCandidates[0]],
      protectedCount: 0,
    });
    mockPurgeTrashNow.mockImplementationOnce(async () => {
      fakeStore.trashedList = [];
      fakeStore.trashedTotal = 2;
      return { purged: 1, protected: 0, changed: 0, cleanupPending: false };
    });
    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Purge 1 recording now' }));
    await waitFor(() =>
      expect(screen.getByRole('status').textContent).toBe(
        '1 recording permanently deleted. 2 recordings remain in Trash.',
      ),
    );
  });

  it('zero purged keeps "0 recordings permanently deleted." and the honest kept/changed parts (Stage13 T3)', async () => {
    fakeStore.trashedTotal = 3;
    mockPreviewTrashPurge.mockResolvedValueOnce({ candidates: purgeCandidates, protectedCount: 1 });
    mockPurgeTrashNow.mockImplementationOnce(async () => {
      fakeStore.trashedList = [];
      fakeStore.trashedTotal = 3; // nothing removed: 1 protected, 1 changed
      return { purged: 0, protected: 1, changed: 1, cleanupPending: false, cleanupBlocked: false };
    });
    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Purge 2 recordings now' }));
    await waitFor(() => {
      const status = screen.getByRole('status');
      expect(status.textContent).toBe(
        '0 recordings permanently deleted. 1 recording still encrypting was kept — try again later. 1 recording changed in Trash was left alone. 3 recordings remain in Trash.',
      );
      // Visible inline status banner — never hidden behind .sr-only.
      expect(status.classList.contains('sr-only')).toBe(false);
    });
  });

  it('re-announces consecutive identical outcomes by replacing the child DOM node in the live region', async () => {
    fakeStore.trashedTotal = 2;
    mockPreviewTrashPurge.mockResolvedValue({ candidates: [], protectedCount: 2 });
    render(TrashPanel);

    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await waitFor(() =>
      expect(screen.getByRole('status').textContent).toMatch(/Nothing in Trash can be purged right now/),
    );
    const status = screen.getByRole('status');
    expect(status.classList.contains('sr-only')).toBe(false);
    const firstChild = status.firstElementChild;
    expect(firstChild).toBeTruthy();

    // Clicking Purge Now a second time with the exact same outcome replaces the child node.
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await waitFor(() => {
      expect(status.firstElementChild).not.toBe(firstChild);
    });
    expect(status.textContent).toMatch(/Nothing in Trash can be purged right now/);
  });

  it('unmounting TrashPanel mid-purge still surfaces cleanupBlocked via error toast', async () => {
    fakeStore.trashedTotal = 2;
    mockPreviewTrashPurge.mockResolvedValueOnce({ candidates: purgeCandidates, protectedCount: 0 });
    const gate = deferred<{
      purged: number;
      protected: number;
      changed: number;
      cleanupPending: boolean;
      cleanupBlocked: boolean;
    }>();
    mockPurgeTrashNow.mockReturnValueOnce(gate.promise);

    const { unmount } = render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Purge 2 recordings now' }));

    // Clinician switches tabs while purge is awaiting.
    unmount();
    gate.resolve({
      purged: 2,
      protected: 0,
      changed: 0,
      cleanupPending: false,
      cleanupBlocked: true,
    });

    await waitFor(() =>
      expect(mockToastsError).toHaveBeenCalledWith(
        expect.stringContaining('Some audio cleanup could not continue automatically and needs attention.'),
      ),
    );
  });

  it('empty preview (candidates: [], protectedCount: 0) refreshes Trash via loadTrashed()', async () => {
    fakeStore.trashedTotal = 2;
    fakeStore.trashedList = [makeTrashed('stale-1')];
    mockPreviewTrashPurge.mockResolvedValueOnce({ candidates: [], protectedCount: 0 });
    render(TrashPanel);

    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await waitFor(() => expect(mockLoadTrashed).toHaveBeenCalledTimes(1));
    await waitFor(() => {
      const status = screen.getByRole('status');
      expect(status.textContent).toBe('Trash is already empty.');
      expect(status.classList.contains('sr-only')).toBe(false);
    });
  });

  it('symmetric busy guards disable Restore by date, Restore all, per-row Restore, and Load more during purge/preview/restore/load/error', async () => {
    // 1) During store.purging === true
    fakeStore.trashedTotal = 80;
    fakeStore.trashedList = [makeTrashed('r1')];
    fakeStore.trashedHasMore = true;
    fakeStore.purging = true;
    render(TrashPanel);
    expect((screen.getByRole('button', { name: 'Restore by deletion date…' }) as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByRole('button', { name: 'Restore all…' }) as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByRole('button', { name: 'Restore' }) as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByRole('button', { name: 'Load more' }) as HTMLButtonElement).disabled).toBe(true);
    cleanup();
    fakeStore.purging = false;

    // 2) During previewing (previewTrashPurge in flight)
    const previewGate = deferred<{ candidates: typeof purgeCandidates; protectedCount: number }>();
    mockPreviewTrashPurge.mockReturnValueOnce(previewGate.promise);
    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    expect((screen.getByRole('button', { name: 'Restore by deletion date…' }) as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByRole('button', { name: 'Restore all…' }) as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByRole('button', { name: 'Restore' }) as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByRole('button', { name: 'Load more' }) as HTMLButtonElement).disabled).toBe(true);
    previewGate.resolve({ candidates: [], protectedCount: 1 });
    await waitFor(() =>
      expect((screen.getByRole('button', { name: 'Restore all…' }) as HTMLButtonElement).disabled).toBe(false),
    );
    cleanup();

    // 3) During trashedError !== null (even when trashedTotal is nonzero)
    fakeStore.trashedError = 'unexpected error';
    render(TrashPanel);
    expect((screen.getByRole('button', { name: 'Restore by deletion date…' }) as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByRole('button', { name: 'Restore all…' }) as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByRole('button', { name: 'Purge Now' }) as HTMLButtonElement).disabled).toBe(true);
    cleanup();
    fakeStore.trashedError = null;

    // 4) During trashedLoading === true
    fakeStore.trashedLoading = true;
    render(TrashPanel);
    expect((screen.getByRole('button', { name: 'Restore by deletion date…' }) as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByRole('button', { name: 'Restore all…' }) as HTMLButtonElement).disabled).toBe(true);
    cleanup();
    fakeStore.trashedLoading = false;

    // 5) During restoring === true
    fakeStore.restoring = true;
    render(TrashPanel);
    expect((screen.getByRole('button', { name: 'Restore by deletion date…' }) as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByRole('button', { name: 'Restore all…' }) as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByRole('button', { name: 'Restore' }) as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByRole('button', { name: 'Load more' }) as HTMLButtonElement).disabled).toBe(true);
  });

  it('trashedLoadMoreError renders inline error with Retry button', async () => {
    fakeStore.trashedTotal = 80;
    fakeStore.trashedList = [makeTrashed('r1')];
    fakeStore.trashedHasMore = true;
    fakeStore.trashedLoadMoreError = 'unexpected error';
    render(TrashPanel);

    expect(screen.getByRole('alert').textContent).toContain("Couldn't load more recordings from Trash.");
    await fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    expect(fakeStore.loadMoreTrashed).toHaveBeenCalledTimes(1);
  });

  it('logs sanitized errors (never raw PHI filenames) to console.error on preview/purge/restore failure', async () => {
    const errSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    fakeStore.trashedTotal = 2;
    fakeStore.trashedList = [makeTrashed('r1')];

    mockPreviewTrashPurge.mockRejectedValueOnce(new Error('cannot stat Smith_John_visit.wav'));
    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await waitFor(() => expect(errSpy).toHaveBeenCalledWith('Failed to preview Trash purge:', 'unexpected error'));

    mockRestoreTrashed.mockRejectedValueOnce(new Error('cannot restore Doe_Jane_2026.wav'));
    await fireEvent.click(screen.getByRole('button', { name: 'Restore' }));
    await waitFor(() => expect(errSpy).toHaveBeenCalledWith('Failed to restore recording:', 'unexpected error'));

    expect(errSpy.mock.calls.flat().join(' ')).not.toContain('Smith');
    expect(errSpy.mock.calls.flat().join(' ')).not.toContain('Doe');
    errSpy.mockRestore();
  });

  // ── Purge Now audit fixes (H4, M4, M5, M7, L6a/b) ───────────────────────

  it('H4: focus restores to Purge Now on Cancel and Escape even when disabling during preview blurred it to document.body', async () => {
    fakeStore.trashedTotal = 2;
    const gate = deferred<{ candidates: typeof purgeCandidates; protectedCount: number }>();
    mockPreviewTrashPurge.mockReturnValueOnce(gate.promise);
    render(TrashPanel);

    const blurToBody = () => {
      // Make document.body programmatically focusable so jsdom (including 30.1.3,
      // where .blur() on a disabled button is a no-op) reliably moves activeElement
      // off purgeBtn onto document.body, matching real WebKit/Chromium behavior.
      document.body.tabIndex = -1;
      document.body.focus();
      expect(document.activeElement).toBe(document.body);
      expect(document.activeElement).not.toBe(purgeBtn);
    };

    const purgeBtn = screen.getByRole('button', { name: 'Purge Now' }) as HTMLButtonElement;
    try {
      purgeBtn.focus();
      await fireEvent.click(purgeBtn);
      expect(purgeBtn.disabled).toBe(true);
      blurToBody();

      gate.resolve({ candidates: purgeCandidates, protectedCount: 0 });
      const cancelBtn = await screen.findByRole('button', { name: 'Cancel' });
      await fireEvent.click(cancelBtn);
      await waitFor(() => expect(purgeBtn.disabled).toBe(false));
      await waitFor(() => expect(document.activeElement).toBe(purgeBtn));

      // Repeat and dismiss with Escape.
      const gate2 = deferred<{ candidates: typeof purgeCandidates; protectedCount: number }>();
      mockPreviewTrashPurge.mockReturnValueOnce(gate2.promise);
      await fireEvent.click(purgeBtn);
      expect(purgeBtn.disabled).toBe(true);
      blurToBody();
      gate2.resolve({ candidates: purgeCandidates, protectedCount: 0 });
      await screen.findByRole('button', { name: 'Cancel' });
      await fireEvent.keyDown(window, { key: 'Escape' });
      await waitFor(() => expect(purgeBtn.disabled).toBe(false));
      await waitFor(() => expect(document.activeElement).toBe(purgeBtn));
    } finally {
      document.body.removeAttribute('tabindex');
    }
  });

  it('H4: focus restores to Purge Now on preview error, protected-only 0-candidate, and purge error; heading when emptied', async () => {
    const errSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    fakeStore.trashedTotal = 2;
    render(TrashPanel);
    const purgeBtn = screen.getByRole('button', { name: 'Purge Now' }) as HTMLButtonElement;

    const blurToBody = () => {
      document.body.tabIndex = -1;
      document.body.focus();
      expect(document.activeElement).toBe(document.body);
      expect(document.activeElement).not.toBe(purgeBtn);
    };

    try {
      // 1. Preview error -> restores to Purge Now
      let rejectPreview!: (e: Error) => void;
      mockPreviewTrashPurge.mockImplementationOnce(() => new Promise((_, rej) => { rejectPreview = rej; }));
      purgeBtn.focus();
      await fireEvent.click(purgeBtn);
      expect(purgeBtn.disabled).toBe(true);
      blurToBody();
      rejectPreview(new Error('preview failed'));
      await waitFor(() => expect(purgeBtn.disabled).toBe(false));
      await waitFor(() => expect(document.activeElement).toBe(purgeBtn));

      // 2. Protected-only 0-candidate -> restores to Purge Now
      const protGate = deferred<{ candidates: typeof purgeCandidates; protectedCount: number }>();
      mockPreviewTrashPurge.mockReturnValueOnce(protGate.promise);
      await fireEvent.click(purgeBtn);
      expect(purgeBtn.disabled).toBe(true);
      blurToBody();
      protGate.resolve({ candidates: [], protectedCount: 2 });
      await waitFor(() => expect(purgeBtn.disabled).toBe(false));
      await waitFor(() => expect(document.activeElement).toBe(purgeBtn));

      // 3. Purge failure -> restores to Purge Now
      mockPreviewTrashPurge.mockResolvedValueOnce({ candidates: purgeCandidates, protectedCount: 0 });
      let rejectPurge!: (e: Error) => void;
      mockPurgeTrashNow.mockImplementationOnce(() => new Promise((_, rej) => { rejectPurge = rej; }));
      await fireEvent.click(purgeBtn);
      await fireEvent.click(screen.getByRole('button', { name: 'Purge 2 recordings now' }));
      expect(purgeBtn.disabled).toBe(true);
      blurToBody();
      rejectPurge(new Error('purge failed'));
      await waitFor(() => expect(purgeBtn.disabled).toBe(false));
      await waitFor(() => expect(document.activeElement).toBe(purgeBtn));

      // 4. Empty 0-candidate preview -> moves focus to Trash heading
      mockPreviewTrashPurge.mockResolvedValueOnce({ candidates: [], protectedCount: 0 });
      mockLoadTrashed.mockImplementationOnce(async () => {
        fakeStore.trashedTotal = 0;
        fakeStore.trashedList = [];
        return { applied: true, total: 0 };
      });
      await fireEvent.click(purgeBtn);
      await waitFor(() => {
        expect((document.activeElement as HTMLElement)?.getAttribute('data-trash-heading')).toBe('');
      });
    } finally {
      document.body.removeAttribute('tabindex');
      errSpy.mockRestore();
    }
  });

  it('M4: announces pre-existing protected rows via remainingProtected (and preview fallback) when result.protected === 0', async () => {
    fakeStore.trashedTotal = 3;
    mockPreviewTrashPurge.mockResolvedValueOnce({
      candidates: [purgeCandidates[0]],
      protectedCount: 2,
    });
    mockPurgeTrashNow.mockResolvedValueOnce({
      purged: 1,
      protected: 0,
      changed: 0,
      cleanupPending: false,
      cleanupBlocked: false,
      remainingProtected: 2,
      remainingAfterRefresh: 2,
    });
    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Purge 1 recording now' }));
    await waitFor(() =>
      expect(screen.getByRole('status').textContent).toBe(
        '1 recording permanently deleted. 2 recordings still encrypting were kept — try again later. 2 recordings remain in Trash.',
      ),
    );

    // Older payload without remainingProtected still falls back to previewProtectedCount when rows remain.
    cleanup();
    fakeStore.trashedTotal = 3;
    mockPreviewTrashPurge.mockResolvedValueOnce({
      candidates: [purgeCandidates[0]],
      protectedCount: 2,
    });
    mockPurgeTrashNow.mockImplementationOnce(async () => {
      fakeStore.trashedTotal = 2;
      return {
        purged: 1,
        protected: 0,
        changed: 0,
        cleanupPending: false,
        cleanupBlocked: false,
      };
    });
    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Purge 1 recording now' }));
    await waitFor(() =>
      expect(screen.getByRole('status').textContent).toBe(
        '1 recording permanently deleted. 2 recordings still encrypting were kept — try again later. 2 recordings remain in Trash.',
      ),
    );

    // When remainingProtected is omitted AND post-purge refresh did not apply
    // (remainingAfterRefresh: null), never fall back to stale trashedTotal.
    cleanup();
    fakeStore.trashedTotal = 3; // stale pre-purge count
    mockPreviewTrashPurge.mockResolvedValueOnce({
      candidates: [purgeCandidates[0]],
      protectedCount: 2,
    });
    mockPurgeTrashNow.mockResolvedValueOnce({
      purged: 1,
      protected: 0,
      changed: 0,
      cleanupPending: false,
      cleanupBlocked: false,
      remainingAfterRefresh: null,
    });
    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Purge 1 recording now' }));
    await waitFor(() =>
      expect(screen.getByRole('status').textContent).toBe('1 recording permanently deleted.'),
    );
  });

  it('M4: 0-candidate protected-only preview announces exact count + retry guidance and refreshes Trash when total is stale', async () => {
    fakeStore.trashedTotal = 5; // stale count
    mockPreviewTrashPurge.mockResolvedValueOnce({ candidates: [], protectedCount: 2 });
    mockLoadTrashed.mockResolvedValueOnce({ applied: true, total: 2 });
    render(TrashPanel);

    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await waitFor(() => expect(mockLoadTrashed).toHaveBeenCalledTimes(1));
    await waitFor(() =>
      expect(screen.getByRole('status').textContent).toBe(
        'Nothing in Trash can be purged right now. 2 recordings still encrypting were kept — try again later.',
      ),
    );
  });

  it('M5: unmounting TrashPanel mid-purge surfaces non-blocked outcomes via success toast', async () => {
    fakeStore.trashedTotal = 3;
    mockPreviewTrashPurge.mockResolvedValueOnce({
      candidates: [purgeCandidates[0]],
      protectedCount: 2,
    });
    const gate = deferred<{
      purged: number;
      protected: number;
      changed: number;
      cleanupPending: boolean;
      cleanupBlocked: boolean;
      remainingProtected: number;
      remainingAfterRefresh: number;
    }>();
    mockPurgeTrashNow.mockReturnValueOnce(gate.promise);

    const { unmount } = render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Purge 1 recording now' }));

    unmount();
    gate.resolve({
      purged: 1,
      protected: 0,
      changed: 0,
      cleanupPending: true,
      cleanupBlocked: false,
      remainingProtected: 2,
      remainingAfterRefresh: 2,
    });

    await waitFor(() =>
      expect(mockToastsSuccess).toHaveBeenCalledWith(
        '1 recording permanently deleted. 2 recordings still encrypting were kept — try again later. Some audio cleanup continues in the background. 2 recordings remain in Trash.',
      ),
    );
    expect(mockToastsError).not.toHaveBeenCalled();
  });

  it('M7: rapid synchronous double-click on confirmPurge executes once with no spurious error toast', async () => {
    fakeStore.trashedTotal = 2;
    mockPreviewTrashPurge.mockResolvedValueOnce({ candidates: purgeCandidates, protectedCount: 0 });
    const purgeGate = deferred<{
      purged: number;
      protected: number;
      changed: number;
      cleanupPending: boolean;
      cleanupBlocked: boolean;
      remainingAfterRefresh: number;
    }>();
    mockPurgeTrashNow.mockReturnValueOnce(purgeGate.promise);

    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    const confirmBtn = screen.getByRole('button', { name: 'Purge 2 recordings now' });
    // Dispatch two clicks synchronously before Svelte flushes DOM teardown.
    confirmBtn.dispatchEvent(new MouseEvent('click', { bubbles: true }));
    confirmBtn.dispatchEvent(new MouseEvent('click', { bubbles: true }));

    expect(mockPurgeTrashNow).toHaveBeenCalledTimes(1);
    expect(mockToastsError).not.toHaveBeenCalled();

    purgeGate.resolve({
      purged: 2,
      protected: 0,
      changed: 0,
      cleanupPending: false,
      cleanupBlocked: false,
      remainingAfterRefresh: 0,
    });
    await waitFor(() =>
      expect(screen.getByRole('status').textContent).toBe('2 recordings permanently deleted.'),
    );
    expect(mockToastsError).not.toHaveBeenCalled();
  });

  it('L6a: empty preview does NOT announce "Trash is already empty." when follow-up loadTrashed() fails', async () => {
    fakeStore.trashedTotal = 2;
    fakeStore.trashedList = [makeTrashed('stale-1')];
    mockPreviewTrashPurge.mockResolvedValueOnce({ candidates: [], protectedCount: 0 });
    mockLoadTrashed.mockImplementationOnce(async () => {
      fakeStore.trashedError = 'unexpected error';
      return { applied: false, total: null };
    });

    render(TrashPanel);
    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await waitFor(() => expect(mockLoadTrashed).toHaveBeenCalledTimes(1));
    expect(screen.getByRole('status').textContent).toBe('');
  });

  it('L6b: warning banner can be dismissed, stale polite banner clears on new action, match-line hides when trashedTotal === 0, and empty icon is aria-hidden', async () => {
    fakeStore.trashedTotal = 2;
    mockPreviewTrashPurge.mockResolvedValueOnce({ candidates: purgeCandidates, protectedCount: 0 });
    mockPurgeTrashNow.mockResolvedValueOnce({
      purged: 2,
      protected: 0,
      changed: 0,
      cleanupPending: false,
      cleanupBlocked: true,
      remainingAfterRefresh: 0,
    });
    render(TrashPanel);

    await fireEvent.click(screen.getByRole('button', { name: 'Purge Now' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Purge 2 recordings now' }));
    await waitFor(() => expect(screen.getByRole('alert')).toBeTruthy());

    // Live-region attributes belong on the inner alert message, NOT the wrapper
    // containing the Dismiss button, so screen readers never read "Dismiss" as alert text.
    const alertEl = screen.getByRole('alert');
    expect(alertEl.getAttribute('aria-live')).toBe('assertive');
    expect(alertEl.getAttribute('aria-atomic')).toBe('true');
    expect(alertEl.parentElement?.getAttribute('aria-live')).toBeNull();

    const dismissBtn = screen.getByRole('button', { name: 'Dismiss warning' });
    dismissBtn.focus();
    await fireEvent.click(dismissBtn);
    expect(screen.queryByRole('alert')).toBeNull();
    // Dismissing restores focus instead of leaving it on document.body.
    await waitFor(() =>
      expect(document.activeElement).toBe(screen.getByRole('button', { name: 'Purge Now' })),
    );
    cleanup();

    // Empty state icon has aria-hidden="true" and match-line does not show when trashedTotal === 0.
    fakeStore.trashedTotal = 0;
    fakeStore.trashedList = [];
    render(TrashPanel);
    expect(document.querySelector('.state-icon')?.getAttribute('aria-hidden')).toBe('true');
    const searchInput = screen.getByLabelText('Search Trash');
    await fireEvent.input(searchInput, { target: { value: 'alpha' } });
    await new Promise((r) => setTimeout(r, 400));
    expect(screen.queryByText(/matches? ·/)).toBeNull();
  });
