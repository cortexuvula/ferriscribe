// @vitest-environment jsdom
import { cleanup, fireEvent, render } from '@testing-library/svelte';
import { tick } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { SpellcheckContextMenuRequest } from './spellcheck_extension';

const suggestSpy = vi.fn<(_word: string, _max?: number) => string[]>(() => []);
const suggestAsyncSpy = vi.fn<(_word: string, _max?: number) => Promise<string[]>>();
const addToUserDictSpy = vi.fn<(_word: string) => Promise<boolean>>(async () => true);
const ignoreInSessionSpy = vi.fn<(_word: string) => void>();
const requestRescanSpy = vi.fn();

vi.mock('./spellchecker', () => ({
  getSpellchecker: () => ({
    ready: true,
    medicalTermCount: 0,
    load: async () => {},
    check: () => false,
    suggest: suggestSpy,
    suggestAsync: suggestAsyncSpy,
    addToUserDict: addToUserDictSpy,
    removeFromUserDict: async () => true,
    ignoreInSession: ignoreInSessionSpy,
    setMedicalEnabled: () => {},
    setUserWords: () => {},
    reloadUserWords: async () => {},
  }),
}));

vi.mock('./spellcheck_extension', () => ({
  requestSpellcheckRescan: (...args: unknown[]) => requestRescanSpy(...args),
}));

import SpellcheckMenu from './SpellcheckMenu.svelte';

beforeEach(() => {
  vi.clearAllMocks();
});

afterEach(() => {
  cleanup();
});

describe('SpellcheckMenu async suggestions, Escape guard, and O(D) rescan', () => {
  it('renders immediately without blocking on sync suggest() and populates async suggestions', async () => {
    let resolveSuggest!: (items: string[]) => void;
    suggestAsyncSpy.mockImplementation(
      () =>
        new Promise<string[]>((resolve) => {
          resolveSuggest = resolve;
        }),
    );

    const request: SpellcheckContextMenuRequest = {
      word: 'paitent',
      from: 1,
      to: 8,
      clientX: 40,
      clientY: 50,
    };

    const { getByText, queryByText } = render(SpellcheckMenu, {
      editor: null,
      request,
      onClose: vi.fn(),
    });

    await tick();
    expect(suggestSpy).not.toHaveBeenCalled();
    expect(suggestAsyncSpy).toHaveBeenCalledWith('paitent', 5);
    expect(getByText('Loading suggestions…')).toBeTruthy();

    resolveSuggest(['patient', 'patent']);
    await tick();
    await Promise.resolve();
    await tick();

    expect(queryByText('Loading suggestions…')).toBeNull();
    expect(getByText('patient')).toBeTruthy();
    expect(getByText('patent')).toBeTruthy();
  });

  it('ignores stale async suggestion results when request changes before resolution', async () => {
    let resolveFirst!: (items: string[]) => void;
    let resolveSecond!: (items: string[]) => void;
    suggestAsyncSpy
      .mockImplementationOnce(
        () =>
          new Promise<string[]>((resolve) => {
            resolveFirst = resolve;
          }),
      )
      .mockImplementationOnce(
        () =>
          new Promise<string[]>((resolve) => {
            resolveSecond = resolve;
          }),
      );

    const view = render(SpellcheckMenu, {
      editor: null,
      request: { word: 'firstbad', from: 1, to: 9, clientX: 10, clientY: 10 },
      onClose: vi.fn(),
    });
    await tick();

    await view.rerender({
      editor: null,
      request: { word: 'secondbad', from: 10, to: 19, clientX: 20, clientY: 20 },
      onClose: vi.fn(),
    });
    await tick();

    // First promise resolves AFTER the request changed — must be discarded.
    resolveFirst(['stale-suggestion']);
    await Promise.resolve();
    await tick();
    expect(view.queryByText('stale-suggestion')).toBeNull();

    resolveSecond(['fresh-suggestion']);
    await Promise.resolve();
    await tick();
    expect(view.getByText('fresh-suggestion')).toBeTruthy();
  });

  it('does not preventDefault Escape when menu is closed, but closes when open', async () => {
    const onClose = vi.fn();
    const view = render(SpellcheckMenu, {
      editor: null,
      request: null,
      onClose,
    });

    const evClosed = new KeyboardEvent('keydown', { key: 'Escape', cancelable: true });
    window.dispatchEvent(evClosed);
    expect(evClosed.defaultPrevented).toBe(false);
    expect(onClose).not.toHaveBeenCalled();

    suggestAsyncSpy.mockResolvedValue([]);
    await view.rerender({
      editor: null,
      request: { word: 'wrng', from: 1, to: 5, clientX: 10, clientY: 10 },
      onClose,
    });
    await tick();

    const evOpen = new KeyboardEvent('keydown', { key: 'Escape', cancelable: true });
    window.dispatchEvent(evOpen);
    expect(evOpen.defaultPrevented).toBe(true);
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it('uses targeted { removeWord } rescan on add-to-dictionary and ignore-in-session', async () => {
    suggestAsyncSpy.mockResolvedValue([]);
    const onClose = vi.fn();
    const request: SpellcheckContextMenuRequest = {
      word: 'myword',
      from: 1,
      to: 7,
      clientX: 10,
      clientY: 10,
    };

    const { getByText } = render(SpellcheckMenu, {
      editor: null,
      request,
      onClose,
    });
    await tick();

    await fireEvent.click(getByText(/Add “myword” to dictionary/));
    expect(addToUserDictSpy).toHaveBeenCalledWith('myword');
    expect(requestRescanSpy).toHaveBeenCalledWith({ removeWord: 'myword' });

    requestRescanSpy.mockClear();
    await fireEvent.click(getByText('Ignore (session)'));
    expect(ignoreInSessionSpy).toHaveBeenCalledWith('myword');
    expect(requestRescanSpy).toHaveBeenCalledWith({ removeWord: 'myword' });
  });

  it('sanitizes errors logged when addToUserDict rejects (PHI-safe)', async () => {
    suggestAsyncSpy.mockResolvedValue([]);
    addToUserDictSpy.mockRejectedValueOnce(new Error('DB rejected John_Doe_1984'));
    const errSpy = vi.spyOn(console, 'error').mockImplementation(() => {});

    const { getByText } = render(SpellcheckMenu, {
      editor: null,
      request: { word: 'John_Doe_1984', from: 1, to: 14, clientX: 10, clientY: 10 },
      onClose: vi.fn(),
    });
    await tick();

    await fireEvent.click(getByText(/Add “John_Doe_1984” to dictionary/));
    expect(errSpy).toHaveBeenCalledTimes(1);
    const logged = errSpy.mock.calls[0].join(' ');
    expect(logged).not.toContain('John_Doe_1984');
    errSpy.mockRestore();
  });
});
