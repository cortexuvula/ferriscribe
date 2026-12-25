// @vitest-environment jsdom
import { cleanup, render, screen, fireEvent, waitFor } from '@testing-library/svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { VocabularyEntry } from '../api/vocabulary';

const mockList = vi.fn();

vi.mock('../api/vocabulary', () => ({
  listVocabularyEntries: (...args: unknown[]) => mockList(...args),
  addVocabularyEntry: vi.fn(),
  updateVocabularyEntry: vi.fn(),
  deleteVocabularyEntry: vi.fn(),
  deleteAllVocabularyEntries: vi.fn(),
}));
vi.mock('../stores/toasts.svelte', () => ({
  toasts: { error: vi.fn(), success: vi.fn(), add: vi.fn() },
}));
vi.mock('../stores/confirm.svelte', () => ({
  confirmDialog: vi.fn(async () => true),
}));

import VocabularyDialog from './VocabularyDialog.svelte';

function entry(id: string, find_text: string, category: string): VocabularyEntry {
  return {
    id,
    find_text,
    replacement: `${find_text}-fixed`,
    category,
    case_sensitive: false,
    priority: 0,
    enabled: true,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  };
}

describe('VocabularyDialog.svelte (#40)', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  afterEach(cleanup);

  it('loads entries once on open and discards stale category responses on fast switch', async () => {
    let resolveAll!: (rows: VocabularyEntry[]) => void;
    mockList
      .mockImplementationOnce(() => new Promise<VocabularyEntry[]>((resolve) => { resolveAll = resolve; }))
      .mockResolvedValueOnce([entry('2', 'lisinopril', 'medication_names')]);

    render(VocabularyDialog, { props: { open: true, onclose: () => {} } });
    // Single IPC on open (previously fired two duplicate loads).
    await waitFor(() => expect(mockList).toHaveBeenCalledTimes(1));
    expect(mockList).toHaveBeenCalledWith(undefined);

    // Switch category while initial 'all' load is still pending.
    const select = document.querySelector('.filter-select') as HTMLSelectElement;
    await fireEvent.change(select, { target: { value: 'medication_names' } });
    await waitFor(() => expect(screen.getByText('lisinopril')).toBeTruthy());

    // Older slow 'all' response arrives — must NOT overwrite 'medication_names' results.
    resolveAll([entry('1', 'stale-term', 'general')]);
    await new Promise((r) => setTimeout(r, 0));
    expect(screen.getByText('lisinopril')).toBeTruthy();
    expect(screen.queryByText('stale-term')).toBeNull();
  });
});
