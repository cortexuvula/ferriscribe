<script lang="ts">
  import { untrack } from 'svelte';
  import { SvelteSet } from 'svelte/reactivity';
  import { requestSpellcheckRescan } from './rich_editor/spellcheck/spellcheck_extension';
  import { userDictionary } from '../stores/userDictionary.svelte';
  import { toasts } from '../stores/toasts.svelte';
  import { pushOverlay, isTopmostOverlay } from '../stores/overlay';
  import { sanitizedErr } from '../utils/sanitizedErr';
  import { onEscape } from '../actions/onEscape';

  const VIRTUALIZE_THRESHOLD = 100;
  const SEARCH_DEBOUNCE_MS = 120;
  const ROW_HEIGHT_PX = 36;
  const OVERSCAN_ROWS = 8;

  interface Props {
    open: boolean;
    onclose: () => void;
  }

  const { open, onclose }: Props = $props();

  let root: HTMLElement | undefined = $state();
  let scrollContainer: HTMLDivElement | undefined = $state();

  // Overlay-stack membership: this dialog stacks on the Settings modal —
  // the stack decides whose Escape is whose.
  $effect(() => {
    if (open && root) {
      return pushOverlay(root);
    }
  });

  /** Escape closes only when this dialog is open AND topmost. When it
   *  didn't handle the keypress, the action lets it pass through (e.g. to
   *  the Settings modal behind it). */
  function handleEscape(): boolean {
    if (!open || !root || !isTopmostOverlay(root)) return false;
    onclose();
    return true;
  }

  let searchText = $state('');
  let debouncedSearch = $state('');
  let newWord = $state('');
  let addError = $state('');
  let adding = $state(false);
  const removingWords = new SvelteSet<string>();

  let scrollTop = $state(0);
  let viewportHeight = $state(400);
  let mutatedInSession = false;

  function flushPendingRescan() {
    if (!mutatedInSession) return;
    mutatedInSession = false;
    requestSpellcheckRescan();
  }

  // Track dialog open lifecycle ONLY: lazy-load once if needed and defer a
  // single editor spellcheck rescan until close (only if edits occurred).
  $effect(() => {
    if (!open) return;
    let active = true;
    untrack(() => {
      mutatedInSession = false;
      searchText = '';
      debouncedSearch = '';
      newWord = '';
      addError = '';
      scrollTop = 0;
      if (!userDictionary.loaded) {
        void userDictionary.load().catch((err) => {
          console.error('Failed to load user dictionary:', sanitizedErr(err));
          if (active) {
            toasts.error(`Failed to load dictionary: ${sanitizedErr(err)}`);
          }
        });
      }
    });
    return () => {
      active = false;
      flushPendingRescan();
    };
  });

  // Measure the scrollable list viewport for row virtualization.
  $effect(() => {
    const el = scrollContainer;
    if (!el) return;
    const measure = () => {
      if (el.clientHeight > 0) viewportHeight = el.clientHeight;
    };
    measure();
    if (typeof ResizeObserver === 'undefined') return;
    const ro = new ResizeObserver(measure);
    ro.observe(el);
    return () => ro.disconnect();
  });

  // Debounce search input for large dictionaries while keeping small lists and
  // clearing instant.
  $effect(() => {
    const value = searchText;
    const large = untrack(() => userDictionary.words.length > VIRTUALIZE_THRESHOLD);
    if (!large || value.trim() === '') {
      debouncedSearch = value;
      return;
    }
    const timer = setTimeout(() => {
      debouncedSearch = value;
    }, SEARCH_DEBOUNCE_MS);
    return () => clearTimeout(timer);
  });

  async function handleAdd() {
    const trimmed = newWord.trim();
    if (!trimmed || adding) return;
    addError = '';
    adding = true;
    try {
      const added = await userDictionary.add(trimmed);
      if (!added) {
        addError = `"${trimmed}" is already in the dictionary.`;
        return;
      }
      mutatedInSession = true;
      newWord = '';
    } catch (err) {
      console.error('Failed to add word:', sanitizedErr(err));
      addError = sanitizedErr(err) || 'Failed to add word.';
    } finally {
      adding = false;
    }
  }

  async function handleRemove(word: string) {
    const key = word.toLowerCase();
    if (removingWords.has(key)) return;
    removingWords.add(key);
    try {
      const removed = await userDictionary.remove(word);
      if (removed) mutatedInSession = true;
    } catch (err) {
      console.error('Failed to remove word:', sanitizedErr(err));
      toasts.error(`Failed to remove word: ${sanitizedErr(err)}`);
    } finally {
      removingWords.delete(key);
    }
  }

  function onAddKeydown(e: KeyboardEvent) {
    if (e.key === 'Enter') {
      e.preventDefault();
      void handleAdd();
    }
  }

  function handleScroll(e: Event) {
    scrollTop = (e.currentTarget as HTMLDivElement).scrollTop;
  }

  // Pre-lowercase words once per list update instead of on every keystroke.
  const indexedWords = $derived(
    userDictionary.words.map((word) => ({ word, lower: word.toLowerCase() })),
  );

  const trimmedQuery = $derived(debouncedSearch.trim());

  const filtered = $derived.by(() => {
    if (!trimmedQuery) return userDictionary.words;
    const q = trimmedQuery.toLowerCase();
    const matches: string[] = [];
    for (const item of indexedWords) {
      if (item.lower.includes(q)) matches.push(item.word);
    }
    return matches;
  });

  // Reset scroll position when the active search query changes (never on add/remove).
  let lastQuery = '';
  $effect(() => {
    const q = trimmedQuery;
    if (q !== lastQuery) {
      lastQuery = q;
      scrollTop = 0;
      if (scrollContainer) scrollContainer.scrollTop = 0;
    }
  });

  const isVirtualized = $derived(filtered.length > VIRTUALIZE_THRESHOLD);

  const visibleRange = $derived.by(() => {
    if (!isVirtualized) {
      return { start: 0, end: filtered.length, topPad: 0, bottomPad: 0 };
    }
    const total = filtered.length;
    const visibleCount = Math.max(1, Math.ceil(viewportHeight / ROW_HEIGHT_PX));
    const maxStart = Math.max(0, total - visibleCount);
    const clampedStart = Math.min(maxStart, Math.max(0, Math.floor(scrollTop / ROW_HEIGHT_PX)));
    const start = Math.max(0, clampedStart - OVERSCAN_ROWS);
    const end = Math.min(total, clampedStart + visibleCount + OVERSCAN_ROWS);
    return {
      start,
      end,
      topPad: start * ROW_HEIGHT_PX,
      bottomPad: (total - end) * ROW_HEIGHT_PX,
    };
  });

  const visibleWords = $derived(
    isVirtualized ? filtered.slice(visibleRange.start, visibleRange.end) : filtered,
  );

  const showInitialLoading = $derived(!userDictionary.loaded && userDictionary.loading);
</script>

<svelte:window use:onEscape={handleEscape} />

{#if open}
  <!-- svelte-ignore a11y_click_events_have_key_events -->
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div class="dict-overlay" bind:this={root} onclick={onclose}>
    <div class="dict-dialog" role="dialog" aria-modal="true" tabindex="-1" aria-label="Manage dictionary" onclick={(e) => e.stopPropagation()}>
      <div class="dict-header">
        <h2>Manage Dictionary</h2>
        <button class="btn-close" aria-label="Close" onclick={onclose}>&times;</button>
      </div>

      <div class="dict-add">
        <input
          class="add-input"
          type="text"
          placeholder="Add a word…"
          bind:value={newWord}
          disabled={adding}
          onkeydown={onAddKeydown}
        />
        <button class="btn-add" onclick={handleAdd} disabled={adding || !newWord.trim()}>
          {adding ? 'Adding…' : '+ Add'}
        </button>
      </div>
      {#if addError}
        <div class="dict-error">{addError}</div>
      {/if}

      <div class="dict-toolbar">
        <input
          class="search-input"
          type="text"
          placeholder="Search dictionary…"
          bind:value={searchText}
        />
      </div>

      <div class="dict-body" bind:this={scrollContainer} onscroll={handleScroll}>
        {#if showInitialLoading}
          <p class="state-text">Loading…</p>
        {:else if filtered.length === 0}
          <p class="state-text">
            {userDictionary.words.length === 0
              ? 'No words in the dictionary yet. Add one above or right-click a misspelled word in the editor.'
              : 'No matches.'}
          </p>
        {:else}
          <ul
            class="word-list"
            style={isVirtualized ? `padding-top: ${visibleRange.topPad}px; padding-bottom: ${visibleRange.bottomPad}px;` : undefined}
            aria-label="User dictionary words"
          >
            {#each visibleWords as word, i (word)}
              {@const idx = visibleRange.start + i + 1}
              {@const isRemoving = removingWords.has(word.toLowerCase())}
              <li
                class="word-row"
                class:virtual-row={isVirtualized}
                aria-setsize={filtered.length}
                aria-posinset={idx}
              >
                <span class="word">{word}</span>
                <button
                  class="btn-remove"
                  aria-label={`Remove ${word}`}
                  disabled={isRemoving}
                  onclick={() => handleRemove(word)}
                >{isRemoving ? 'Removing…' : 'Remove'}</button>
              </li>
            {/each}
          </ul>
        {/if}
      </div>

      <div class="dict-footer">
        <span class="footer-count">
          {filtered.length} shown{trimmedQuery ? ` of ${userDictionary.words.length}` : ''}
        </span>
      </div>
    </div>
  </div>
{/if}

<style>
  .dict-overlay {
    position: fixed;
    inset: 0;
    background: var(--scrim);
    display: flex;
    align-items: center;
    justify-content: center;
    z-index: 1000;
  }
  .dict-dialog {
    background: var(--bg-card);
    color: var(--text-primary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    width: 90vw;
    max-width: 560px;
    max-height: 80vh;
    display: flex;
    flex-direction: column;
    overflow: hidden;
    box-shadow: var(--shadow-lg);
  }

  .dict-header {
    display: flex;
    justify-content: space-between;
    align-items: center;
    padding: 14px 20px;
    border-bottom: 1px solid var(--border);
    flex: 0 0 auto;
  }
  .dict-header h2 { margin: 0; font-size: 1.1rem; font-weight: 600; }
  .btn-close {
    background: none;
    border: none;
    color: var(--text-secondary);
    font-size: 1.4rem;
    line-height: 1;
    padding: 4px 8px;
    cursor: pointer;
    border-radius: var(--radius-sm);
  }
  .btn-close:hover { background: var(--bg-hover); color: var(--text-primary); }

  .dict-add {
    display: flex;
    gap: 8px;
    padding: 12px 20px 8px;
    flex: 0 0 auto;
  }
  .add-input {
    flex: 1 1 auto;
    min-width: 0;
    padding: 6px 10px;
    border-radius: var(--radius-sm);
    border: 1px solid var(--border);
    background: var(--bg-input);
    color: var(--text-primary);
    font-size: 0.9rem;
  }
  .btn-add {
    flex: 0 0 auto;
    padding: 6px 14px;
    border-radius: var(--radius-sm);
    border: none;
    background: var(--accent-solid);
    color: var(--text-inverse);
    cursor: pointer;
    white-space: nowrap;
    font-size: 0.9rem;
  }
  .btn-add:disabled { opacity: 0.5; cursor: not-allowed; }
  .btn-add:not(:disabled):hover { background: var(--accent-solid-hover); }

  .dict-error {
    color: var(--danger-text);
    padding: 0 20px 8px;
    font-size: 0.85rem;
  }

  .dict-toolbar {
    padding: 4px 20px 10px;
    border-bottom: 1px solid var(--border);
    flex: 0 0 auto;
  }
  .search-input {
    width: 100%;
    padding: 6px 10px;
    border-radius: var(--radius-sm);
    border: 1px solid var(--border);
    background: var(--bg-input);
    color: var(--text-primary);
    font-size: 0.9rem;
    box-sizing: border-box;
  }

  .dict-body {
    flex: 1 1 auto;
    overflow-y: auto;
    min-height: 0;
    padding: 6px 20px 12px;
  }
  .state-text {
    text-align: center;
    color: var(--text-secondary);
    padding: 24px 8px;
    font-size: 0.9rem;
  }
  .word-list {
    list-style: none;
    margin: 0;
    padding: 0;
  }
  .word-row {
    display: flex;
    justify-content: space-between;
    align-items: center;
    padding: 6px 4px;
    border-bottom: 1px solid var(--border-light);
    gap: 12px;
  }
  .word-row.virtual-row {
    height: 36px;
    box-sizing: border-box;
  }
  .word {
    font-family: var(--font-mono);
    font-size: 0.9rem;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .btn-remove {
    flex: 0 0 auto;
    padding: 3px 10px;
    border-radius: 3px;
    border: 1px solid color-mix(in srgb, var(--danger) 40%, transparent);
    background: transparent;
    color: var(--danger-text);
    cursor: pointer;
    font-size: 0.78rem;
  }
  .btn-remove:disabled { opacity: 0.5; cursor: not-allowed; }
  .btn-remove:not(:disabled):hover { background: var(--danger-bg); color: var(--danger-text); }

  .dict-footer {
    padding: 10px 20px;
    border-top: 1px solid var(--border);
    flex: 0 0 auto;
  }
  .footer-count {
    font-size: 0.82rem;
    color: var(--text-secondary);
  }
</style>
