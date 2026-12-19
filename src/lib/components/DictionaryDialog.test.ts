// @vitest-environment jsdom
import { render, screen, fireEvent, waitFor, cleanup } from '@testing-library/svelte';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

const mockListUserDict = vi.fn<() => Promise<string[]>>();
const mockAddUserDict = vi.fn<(word: string) => Promise<boolean>>();
const mockRemoveUserDict = vi.fn<(word: string) => Promise<boolean>>();

vi.mock('../api/userDictionary', () => ({
  listUserDict: () => mockListUserDict(),
  addUserDict: (word: string) => mockAddUserDict(word),
  removeUserDict: (word: string) => mockRemoveUserDict(word),
}));

const mockSetUserWords = vi.fn();
vi.mock('./rich_editor/spellcheck/spellchecker', () => ({
  getSpellchecker: () => ({
    ready: true,
    setUserWords: (words: string[]) => mockSetUserWords(words),
    addToUserDict: vi.fn(async () => true),
    removeFromUserDict: vi.fn(async () => true),
    reloadUserWords: vi.fn(async () => {}),
  }),
}));

const mockRequestSpellcheckRescan = vi.fn();
vi.mock('./rich_editor/spellcheck/spellcheck_extension', () => ({
  requestSpellcheckRescan: (...args: unknown[]) => mockRequestSpellcheckRescan(...args),
}));

const mockToastError = vi.fn();
vi.mock('../stores/toasts.svelte', () => ({
  toasts: { error: (...args: unknown[]) => mockToastError(...args) },
}));

import DictionaryDialog from './DictionaryDialog.svelte';
import { userDictionary } from '../stores/userDictionary.svelte';

beforeEach(() => {
  vi.clearAllMocks();
  mockListUserDict.mockResolvedValue(['atenolol', 'metformin']);
  mockAddUserDict.mockResolvedValue(true);
  mockRemoveUserDict.mockResolvedValue(true);
  userDictionary.reset();
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

describe('DictionaryDialog', () => {
  it('reuses loaded userDictionary store with zero redundant listUserDict IPCs on open/add/remove/close', async () => {
    await userDictionary.load();
    expect(mockListUserDict).toHaveBeenCalledTimes(1);

    const onclose = vi.fn();
    const { rerender } = render(DictionaryDialog, { open: true, onclose });

    const listEl = screen.getByRole('list', { name: 'User dictionary words' });
    expect(screen.getByText('atenolol')).toBeTruthy();
    expect(screen.getByText('metformin')).toBeTruthy();
    expect(mockListUserDict).toHaveBeenCalledTimes(1); // zero IPC on dialog open

    // Add a word incrementally — list element stays mounted (no Loading flash / scroll reset).
    const addInput = screen.getByPlaceholderText('Add a word…');
    await fireEvent.input(addInput, { target: { value: 'lisinopril' } });
    await fireEvent.click(screen.getByRole('button', { name: '+ Add' }));

    await waitFor(() => expect(screen.getByText('lisinopril')).toBeTruthy());
    expect(screen.getByRole('list', { name: 'User dictionary words' })).toBe(listEl);
    expect(mockListUserDict).toHaveBeenCalledTimes(1); // still zero refetches
    expect(mockRequestSpellcheckRescan).not.toHaveBeenCalled(); // deferred until close!

    // Remove a word incrementally — list element still stays mounted.
    await fireEvent.click(screen.getByRole('button', { name: 'Remove atenolol' }));
    await waitFor(() => expect(screen.queryByText('atenolol')).toBeNull());
    expect(screen.getByRole('list', { name: 'User dictionary words' })).toBe(listEl);
    expect(mockListUserDict).toHaveBeenCalledTimes(1);
    expect(mockRequestSpellcheckRescan).not.toHaveBeenCalled();

    // Closing after mutations triggers exactly ONE deferred rescan.
    await rerender({ open: false, onclose });
    expect(mockRequestSpellcheckRescan).toHaveBeenCalledTimes(1);
  });

  it('does not trigger requestSpellcheckRescan when opened and closed without edits', async () => {
    await userDictionary.load();
    const onclose = vi.fn();
    const { rerender } = render(DictionaryDialog, { open: true, onclose });
    expect(screen.getByText('atenolol')).toBeTruthy();

    await rerender({ open: false, onclose });
    expect(mockRequestSpellcheckRescan).not.toHaveBeenCalled();
  });

  it('prevents double-submit on rapid add and remove clicks via per-action busy guards', async () => {
    await userDictionary.load();
    let resolveAdd!: (added: boolean) => void;
    mockAddUserDict.mockReturnValueOnce(
      new Promise<boolean>((resolve) => {
        resolveAdd = resolve;
      }),
    );

    render(DictionaryDialog, { open: true, onclose: vi.fn() });
    const addInput = screen.getByPlaceholderText('Add a word…');
    await fireEvent.input(addInput, { target: { value: 'ozempic' } });

    const addBtn = screen.getByRole('button', { name: '+ Add' });
    await fireEvent.click(addBtn);
    await fireEvent.keyDown(addInput, { key: 'Enter' });
    expect(mockAddUserDict).toHaveBeenCalledTimes(1);

    resolveAdd(true);
    await waitFor(() => expect(screen.getByText('ozempic')).toBeTruthy());

    let resolveRemove!: (removed: boolean) => void;
    mockRemoveUserDict.mockReturnValueOnce(
      new Promise<boolean>((resolve) => {
        resolveRemove = resolve;
      }),
    );
    const removeBtn = screen.getByRole('button', { name: 'Remove ozempic' });
    await fireEvent.click(removeBtn);
    await fireEvent.click(removeBtn);
    expect(mockRemoveUserDict).toHaveBeenCalledTimes(1);

    resolveRemove(true);
    await waitFor(() => expect(screen.queryByText('ozempic')).toBeNull());
  });

  it('aligns footer count with trimmed search text', async () => {
    await userDictionary.load();
    render(DictionaryDialog, { open: true, onclose: vi.fn() });

    const searchInput = screen.getByPlaceholderText('Search dictionary…');
    await fireEvent.input(searchInput, { target: { value: '   ' } });
    expect(screen.getByText('2 shown')).toBeTruthy();
    expect(screen.queryByText('2 shown of 2')).toBeNull();

    await fireEvent.input(searchInput, { target: { value: '  met  ' } });
    expect(screen.getByText('1 shown of 2')).toBeTruthy();
  });

  it('virtualizes large lists (>100 words) and debounces search input', async () => {
    vi.useFakeTimers();
    const bigList = Array.from({ length: 500 }, (_, i) => `term${String(i).padStart(4, '0')}`);
    mockListUserDict.mockResolvedValueOnce(bigList);
    await userDictionary.load();

    render(DictionaryDialog, { open: true, onclose: vi.fn() });

    const rows = screen.getAllByRole('listitem');
    expect(rows.length).toBeLessThan(50);
    expect(rows[0].getAttribute('aria-setsize')).toBe('500');
    expect(rows[0].getAttribute('aria-posinset')).toBe('1');
    expect(screen.getByText('500 shown')).toBeTruthy();

    // Debounced search on large lists: does not re-filter synchronously on first keystroke.
    const searchInput = screen.getByPlaceholderText('Search dictionary…');
    await fireEvent.input(searchInput, { target: { value: 'term0499' } });
    expect(screen.getByText('500 shown')).toBeTruthy();

    await vi.advanceTimersByTimeAsync(150);
    expect(screen.getByText('1 shown of 500')).toBeTruthy();
    expect(screen.getByText('term0499')).toBeTruthy();
  });

  it('sanitizes caught backend errors in console logs and toasts (PHI-safe)', async () => {
    const errSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    mockListUserDict.mockRejectedValueOnce(new Error('SQL failed for patient-name-phi'));

    render(DictionaryDialog, { open: true, onclose: vi.fn() });

    await waitFor(() => expect(mockToastError).toHaveBeenCalledWith('Failed to load dictionary: unexpected error'));
    expect(errSpy).toHaveBeenCalledWith('Failed to load user dictionary:', 'unexpected error');
    errSpy.mockRestore();
  });
});
