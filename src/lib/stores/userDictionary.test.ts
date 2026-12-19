import { describe, it, expect, vi, beforeEach } from 'vitest';

const mockListUserDict = vi.fn<() => Promise<string[]>>();
const mockAddUserDict = vi.fn<(word: string) => Promise<boolean>>();
const mockRemoveUserDict = vi.fn<(word: string) => Promise<boolean>>();

vi.mock('../api/userDictionary', () => ({
  listUserDict: () => mockListUserDict(),
  addUserDict: (word: string) => mockAddUserDict(word),
  removeUserDict: (word: string) => mockRemoveUserDict(word),
}));

const mockSpell = {
  ready: false,
  addToUserDict: vi.fn<(word: string) => Promise<boolean>>(),
  removeFromUserDict: vi.fn<(word: string) => Promise<boolean>>(),
  reloadUserWords: vi.fn<() => Promise<void>>(),
  setUserWords: vi.fn<(words: string[]) => void>(),
};

vi.mock('../components/rich_editor/spellcheck/spellchecker', () => ({
  getSpellchecker: () => mockSpell,
}));

import { userDictionary } from './userDictionary.svelte';

beforeEach(() => {
  vi.clearAllMocks();
  mockSpell.ready = false;
  mockSpell.addToUserDict.mockResolvedValue(true);
  mockSpell.removeFromUserDict.mockResolvedValue(true);
  mockSpell.reloadUserWords.mockResolvedValue(undefined);
  mockListUserDict.mockResolvedValue([]);
  mockAddUserDict.mockResolvedValue(true);
  mockRemoveUserDict.mockResolvedValue(true);
  userDictionary.reset();
});

describe('userDictionary store', () => {
  it('starts unloaded with null count and loads once on first load()', async () => {
    expect(userDictionary.loaded).toBe(false);
    expect(userDictionary.count).toBeNull();

    mockListUserDict.mockResolvedValueOnce(['metformin', 'Atenolol']);
    const words = await userDictionary.load();

    expect(words).toEqual(['Atenolol', 'metformin']);
    expect(userDictionary.loaded).toBe(true);
    expect(userDictionary.loading).toBe(false);
    expect(userDictionary.count).toBe(2);
    expect(mockListUserDict).toHaveBeenCalledTimes(1);

    // Subsequent non-forced load() is a cache hit with zero IPC.
    const cached = await userDictionary.load();
    expect(cached).toEqual(['Atenolol', 'metformin']);
    expect(mockListUserDict).toHaveBeenCalledTimes(1);
  });

  it('keeps loaded=false and count=null when initial load fails', async () => {
    mockListUserDict.mockRejectedValueOnce(new Error('db locked'));
    await expect(userDictionary.load()).rejects.toThrow('db locked');

    expect(userDictionary.loaded).toBe(false);
    expect(userDictionary.loading).toBe(false);
    expect(userDictionary.count).toBeNull();
    expect(userDictionary.loadError).toBe('unexpected error');
  });

  it('coalesces concurrent non-forced load() calls into a single IPC', async () => {
    let resolveLoad!: (words: string[]) => void;
    mockListUserDict.mockReturnValueOnce(
      new Promise<string[]>((resolve) => {
        resolveLoad = resolve;
      }),
    );

    const p1 = userDictionary.load();
    const p2 = userDictionary.load();
    expect(mockListUserDict).toHaveBeenCalledTimes(1);
    expect(userDictionary.loading).toBe(true);

    resolveLoad(['lisinopril']);
    const [r1, r2] = await Promise.all([p1, p2]);
    expect(r1).toEqual(['lisinopril']);
    expect(r2).toEqual(['lisinopril']);
    expect(userDictionary.loading).toBe(false);
  });

  it('updates words incrementally in sorted order on add/remove without setting loading or refetching', async () => {
    mockListUserDict.mockResolvedValueOnce(['atenolol', 'metformin']);
    await userDictionary.load();
    expect(mockSpell.setUserWords).toHaveBeenCalledWith(['atenolol', 'metformin']);
    mockSpell.setUserWords.mockClear();

    const added = await userDictionary.add('  Lisinopril  ');
    expect(added).toBe(true);
    expect(userDictionary.loading).toBe(false);
    expect(mockListUserDict).toHaveBeenCalledTimes(1); // no refetch!
    expect(mockAddUserDict).toHaveBeenCalledWith('Lisinopril');
    expect(userDictionary.words).toEqual(['atenolol', 'Lisinopril', 'metformin']);
    expect(userDictionary.count).toBe(3);
    expect(mockSpell.setUserWords).toHaveBeenCalledWith(['atenolol', 'Lisinopril', 'metformin']);

    // Duplicate add (backend returns false) leaves list unchanged.
    mockAddUserDict.mockResolvedValueOnce(false);
    const dup = await userDictionary.add('lisinopril');
    expect(dup).toBe(false);
    expect(userDictionary.words).toEqual(['atenolol', 'Lisinopril', 'metformin']);

    // Incremental remove.
    mockSpell.setUserWords.mockClear();
    const removed = await userDictionary.remove('Lisinopril');
    expect(removed).toBe(true);
    expect(userDictionary.loading).toBe(false);
    expect(mockListUserDict).toHaveBeenCalledTimes(1); // still no refetch!
    expect(mockRemoveUserDict).toHaveBeenCalledWith('Lisinopril');
    expect(userDictionary.words).toEqual(['atenolol', 'metformin']);
    expect(userDictionary.count).toBe(2);
    expect(mockSpell.setUserWords).toHaveBeenCalledWith(['atenolol', 'metformin']);
  });

  it('delegates add/remove to spellchecker when store is unloaded without triggering listUserDict', async () => {
    expect(userDictionary.loaded).toBe(false);

    const added = await userDictionary.add('  metformin  ');
    expect(added).toBe(true);
    expect(mockSpell.addToUserDict).toHaveBeenCalledWith('metformin');
    expect(mockAddUserDict).not.toHaveBeenCalled();
    expect(mockListUserDict).not.toHaveBeenCalled();
    expect(userDictionary.loaded).toBe(false);
    expect(userDictionary.count).toBeNull();

    const removed = await userDictionary.remove('metformin');
    expect(removed).toBe(true);
    expect(mockSpell.removeFromUserDict).toHaveBeenCalledWith('metformin');
    expect(mockRemoveUserDict).not.toHaveBeenCalled();
    expect(mockListUserDict).not.toHaveBeenCalled();
    expect(userDictionary.loaded).toBe(false);
  });

  it('refresh() pushes directly to setUserWords without triggering reloadUserWords', async () => {
    mockListUserDict.mockResolvedValueOnce(['ozempic']);
    await userDictionary.refresh();
    expect(userDictionary.words).toEqual(['ozempic']);
    expect(mockSpell.setUserWords).toHaveBeenCalledWith(['ozempic']);
    expect(mockSpell.reloadUserWords).not.toHaveBeenCalled();

    mockSpell.ready = true;
    mockSpell.setUserWords.mockClear();
    mockListUserDict.mockResolvedValueOnce(['ozempic', 'rybelsus', 'wegovy']);
    await userDictionary.refresh();
    expect(mockSpell.setUserWords).toHaveBeenCalledWith(['ozempic', 'rybelsus', 'wegovy']);
    expect(mockSpell.reloadUserWords).not.toHaveBeenCalled();
  });

  it('preserves mid-load mutations so an in-flight load cannot clobber them', async () => {
    let resolveLoad!: (words: string[]) => void;
    mockListUserDict.mockReturnValueOnce(
      new Promise<string[]>((resolve) => {
        resolveLoad = resolve;
      }),
    );

    const loadPromise = userDictionary.load();
    await userDictionary.add('metformin');
    await userDictionary.remove('atenolol');

    resolveLoad(['atenolol', 'lisinopril']);
    await loadPromise;

    expect(userDictionary.words).toEqual(['lisinopril', 'metformin']);
    expect(mockSpell.setUserWords).toHaveBeenCalledWith(['lisinopril', 'metformin']);
  });
});
