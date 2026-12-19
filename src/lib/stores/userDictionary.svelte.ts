import { addUserDict, listUserDict, removeUserDict } from '../api/userDictionary';
import { getSpellchecker } from '../components/rich_editor/spellcheck/spellchecker';
import { sanitizedErr } from '../utils/sanitizedErr';

type SpellcheckerWithSync = ReturnType<typeof getSpellchecker> & {
  setUserWords?: (words: string[]) => void;
};

function hasSetUserWords(
  spell: SpellcheckerWithSync,
): spell is SpellcheckerWithSync & { setUserWords: (words: string[]) => void } {
  return 'setUserWords' in spell && typeof spell.setUserWords === 'function';
}

function compareCaseInsensitive(a: string, b: string): number {
  const la = a.toLowerCase();
  const lb = b.toLowerCase();
  if (la < lb) return -1;
  if (la > lb) return 1;
  return 0;
}

function insertWordSorted(words: string[], word: string): string[] {
  const lower = word.toLowerCase();
  let lo = 0;
  let hi = words.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    const midLower = words[mid].toLowerCase();
    if (midLower === lower) return words;
    if (midLower < lower) {
      lo = mid + 1;
    } else {
      hi = mid;
    }
  }
  const next = words.slice();
  next.splice(lo, 0, word);
  return next;
}

function removeWordCaseInsensitive(words: string[], word: string): string[] {
  const lower = word.toLowerCase();
  const idx = words.findIndex((w) => w.toLowerCase() === lower);
  if (idx === -1) return words;
  const next = words.slice();
  next.splice(idx, 1);
  return next;
}

/**
 * Unified Svelte 5 reactive store for the per-user spellcheck dictionary.
 *
 * Single source of truth shared across Settings (`DataManagement`),
 * `DictionaryDialog`, SSE sync events (`App.svelte`), and the spellchecker:
 * - Lazy-loaded once via `load()`; subsequent consumers read reactive state
 *   with zero extra `user_dict_list` IPC round-trips.
 * - `add()` and `remove()` update `words` incrementally in case-insensitive
 *   sorted order without triggering a full `listUserDict()` reload or setting
 *   `loading = true`.
 * - Preserves mid-load local additions/removals so a slower in-flight
 *   `listUserDict()` cannot clobber newer mutations.
 */
class UserDictionaryStore {
  /** Active user-dictionary words, sorted case-insensitively. */
  words = $state.raw<string[]>([]);
  /** True once at least one load/refresh has succeeded. */
  loaded = $state(false);
  /** True only while a `load()` or `refresh()` IPC is in flight (never during `add`/`remove`). */
  loading = $state(false);
  /** Sanitized error message from the last failed load/refresh, or null. */
  loadError = $state<string | null>(null);

  /** Null while unloaded (distinct from a confirmed 0-word dictionary). */
  get count(): number | null {
    return this.loaded ? this.words.length : null;
  }

  private loadEpoch = 0;
  private inFlightLoad: Promise<string[]> | null = null;
  private inFlightAdds = new Map<string, string>();
  private inFlightRemoves = new Set<string>();

  /**
   * Load the user dictionary from the backend if not yet loaded (or always when
   * `force === true`). Concurrent non-forced loads coalesce into one request.
   */
  load(force = false): Promise<string[]> {
    if (this.loaded && !force) {
      return Promise.resolve(this.words);
    }
    if (!force && this.inFlightLoad) {
      return this.inFlightLoad;
    }

    const epoch = ++this.loadEpoch;
    this.inFlightAdds.clear();
    this.inFlightRemoves.clear();
    this.loading = true;

    const pending = (async (): Promise<string[]> => {
      try {
        const raw = await listUserDict();
        if (epoch !== this.loadEpoch) {
          return this.words;
        }
        let next = raw.slice().sort(compareCaseInsensitive);
        for (const removedLower of this.inFlightRemoves) {
          next = removeWordCaseInsensitive(next, removedLower);
        }
        for (const addedWord of this.inFlightAdds.values()) {
          next = insertWordSorted(next, addedWord);
        }
        this.words = next;
        this.loaded = true;
        this.loadError = null;

        const spell = getSpellchecker() as SpellcheckerWithSync;
        if (hasSetUserWords(spell)) {
          spell.setUserWords(next);
        }
        return next;
      } catch (err) {
        if (epoch === this.loadEpoch) {
          this.loadError = sanitizedErr(err);
        }
        throw err;
      } finally {
        if (epoch === this.loadEpoch) {
          this.loading = false;
          this.inFlightLoad = null;
          this.inFlightAdds.clear();
          this.inFlightRemoves.clear();
        }
      }
    })();

    this.inFlightLoad = pending;
    return pending;
  }

  /**
   * Force a fresh reload from the backend (e.g. after a remote
   * `user-dictionary-changed` SSE notification) and synchronize the active
   * spellchecker without eagerly loading `nspell` before an editor mounts.
   */
  async refresh(): Promise<string[]> {
    const words = await this.load(true);
    const spell = getSpellchecker() as SpellcheckerWithSync;
    if (!hasSetUserWords(spell) && spell.ready) {
      await spell.reloadUserWords();
    }
    return words;
  }

  /**
   * Persist a new word and update the reactive list + spellchecker
   * incrementally without refetching the full list.
   */
  async add(word: string): Promise<boolean> {
    const trimmed = word.trim();
    if (!trimmed) return false;

    const spell = getSpellchecker() as SpellcheckerWithSync;
    const useDirectApi = this.loaded && hasSetUserWords(spell);
    const added = useDirectApi
      ? await addUserDict(trimmed)
      : await spell.addToUserDict(trimmed);

    const lower = trimmed.toLowerCase();
    if (this.loading) {
      this.inFlightRemoves.delete(lower);
      if (added) this.inFlightAdds.set(lower, trimmed);
    }

    if (added && this.loaded) {
      this.words = insertWordSorted(this.words, trimmed);
      if (hasSetUserWords(spell)) {
        spell.setUserWords(this.words);
      }
    }

    return added;
  }

  /**
   * Remove a word from the backend and update the reactive list + spellchecker
   * incrementally without refetching the full list.
   */
  async remove(word: string): Promise<boolean> {
    const spell = getSpellchecker() as SpellcheckerWithSync;
    const useDirectApi = this.loaded && hasSetUserWords(spell);
    const removed = useDirectApi
      ? await removeUserDict(word)
      : await spell.removeFromUserDict(word);

    const lower = word.toLowerCase();
    if (this.loading) {
      this.inFlightAdds.delete(lower);
      this.inFlightRemoves.add(lower);
    }

    if (this.loaded) {
      const next = removeWordCaseInsensitive(this.words, word);
      if (next !== this.words) {
        this.words = next;
      }
      if (hasSetUserWords(spell)) {
        spell.setUserWords(this.words);
      }
    }

    return removed;
  }

  /** Reset store state (for tests). */
  reset(): void {
    ++this.loadEpoch;
    this.words = [];
    this.loaded = false;
    this.loading = false;
    this.loadError = null;
    this.inFlightLoad = null;
    this.inFlightAdds.clear();
    this.inFlightRemoves.clear();
  }
}

export const userDictionary = new UserDictionaryStore();
