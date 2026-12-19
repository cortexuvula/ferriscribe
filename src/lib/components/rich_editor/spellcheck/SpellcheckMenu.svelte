<!--
  Custom contextmenu for misspelled words. Rendered by RichEditor in
  response to the Spellcheck extension's onContextMenu callback.

  Performance: renders immediately and populates suggestions asynchronously via
  `spell.suggestAsync()` (off-thread Web Worker) so right-clicking never blocks
  the UI thread.

  PHI safety: word content is rendered to the DOM (it's user-visible text
  the user just typed) but never sent to console, logs, or telemetry.
-->
<script lang="ts">
  import type { Editor } from '@tiptap/core';
  import { getSpellchecker } from './spellchecker';
  import {
    requestSpellcheckRescan,
    type SpellcheckContextMenuRequest,
  } from './spellcheck_extension';
  import { userDictionary } from '../../../stores/userDictionary.svelte';
  import { sanitizedErr } from '../../../utils/sanitizedErr';

  interface Props {
    editor: Editor | null;
    request: SpellcheckContextMenuRequest | null;
    onClose: () => void;
  }

  const { editor, request, onClose }: Props = $props();

  let menuEl = $state<HTMLDivElement | null>(null);
  let menuLeft = $state(0);
  let menuTop = $state(0);
  let suggestions = $state<string[]>([]);
  let loadingSuggestions = $state(false);

  const spell = getSpellchecker();

  // Fetch suggestions asynchronously whenever the context-menu target changes
  // so opening the menu never freezes the main thread on edit-distance-2 search.
  $effect(() => {
    if (!request) {
      suggestions = [];
      loadingSuggestions = false;
      return;
    }

    const word = request.word;
    let cancelled = false;
    suggestions = [];
    loadingSuggestions = true;

    const promise =
      typeof spell.suggestAsync === 'function'
        ? spell.suggestAsync(word, 5)
        : Promise.resolve(spell.suggest(word, 5));

    promise
      .then((res) => {
        if (!cancelled) {
          suggestions = res;
          loadingSuggestions = false;
        }
      })
      .catch(() => {
        if (!cancelled) {
          suggestions = [];
          loadingSuggestions = false;
        }
      });

    return () => {
      cancelled = true;
    };
  });

  // Clamp the menu to the viewport after it mounts (and after async suggestions
  // arrive and resize the menu) so it stays on-screen near edges.
  $effect(() => {
    if (!request) return;
    // Track suggestion count & loading state so height changes re-clamp.
    void suggestions.length;
    void loadingSuggestions;

    let nextLeft = request.clientX;
    let nextTop = request.clientY;
    if (menuEl) {
      const rect = menuEl.getBoundingClientRect();
      const margin = 8;
      if (nextLeft + rect.width > window.innerWidth - margin) {
        nextLeft = window.innerWidth - rect.width - margin;
      }
      if (nextTop + rect.height > window.innerHeight - margin) {
        nextTop = window.innerHeight - rect.height - margin;
      }
      nextLeft = Math.max(margin, nextLeft);
      nextTop = Math.max(margin, nextTop);
    }
    menuLeft = nextLeft;
    menuTop = nextTop;
  });

  function applySuggestion(s: string) {
    if (!editor || !request) return;
    editor
      .chain()
      .focus()
      .insertContentAt({ from: request.from, to: request.to }, s)
      .run();
    onClose();
  }

  async function addToDictionary() {
    if (!request) return;
    const word = request.word;
    try {
      await userDictionary.add(word);
      // Strip matching decorations in O(D) across all active editors.
      requestSpellcheckRescan({ removeWord: word });
    } catch (err) {
      console.error('Failed to add word to dictionary:', sanitizedErr(err));
    }
    onClose();
  }

  function ignoreForSession() {
    if (!request) return;
    const word = request.word;
    spell.ignoreInSession(word);
    requestSpellcheckRescan({ removeWord: word });
    onClose();
  }

  function onKey(e: KeyboardEvent) {
    if (!request) return;
    if (e.key === 'Escape') {
      e.preventDefault();
      onClose();
    }
  }

  function onWindowMouseDown(e: MouseEvent) {
    // Guard: only act when the menu is actually mounted/open. This also
    // prevents firing on the initial right-click that opened the menu —
    // at that point menuEl is bound but `request` only becomes non-null
    // after this event has already dispatched.
    if (request == null || menuEl == null) return;
    const target = e.target as Node | null;
    if (target && !menuEl.contains(target)) {
      onClose();
    }
  }
</script>

<svelte:window onkeydown={onKey} onmousedown={onWindowMouseDown} />

{#if request}
  <div
    bind:this={menuEl}
    class="spellcheck-menu"
    style="left: {menuLeft}px; top: {menuTop}px"
    role="menu"
    aria-label="Spelling suggestions for {request.word}"
  >
    {#if loadingSuggestions}
      <div class="empty">Loading suggestions…</div>
    {:else if suggestions.length === 0}
      <div class="empty">No suggestions</div>
    {:else}
      {#each suggestions as s (s)}
        <button type="button" role="menuitem" onclick={() => applySuggestion(s)}>
          {s}
        </button>
      {/each}
    {/if}
    <div class="sep" aria-hidden="true"></div>
    <button type="button" role="menuitem" onclick={addToDictionary}>
      Add &ldquo;{request.word}&rdquo; to dictionary
    </button>
    <button type="button" role="menuitem" onclick={ignoreForSession}>Ignore (session)</button>
    <button type="button" role="menuitem" onclick={onClose}>Cancel</button>
  </div>
{/if}

<style>
  .spellcheck-menu {
    position: fixed;
    z-index: 100;
    min-width: 200px;
    background: var(--bg-card);
    border: 1px solid var(--border);
    border-radius: 6px;
    box-shadow: var(--shadow-lg);
    padding: 4px;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .spellcheck-menu button {
    background: transparent;
    color: var(--text-primary);
    border: none;
    border-radius: 4px;
    padding: 6px 10px;
    font-size: 13px;
    text-align: left;
    cursor: pointer;
    white-space: nowrap;
  }
  .spellcheck-menu button:hover {
    background-color: var(--bg-hover);
  }
  .empty {
    padding: 6px 10px;
    color: var(--text-secondary);
    font-size: 13px;
    font-style: italic;
  }
  .sep {
    height: 1px;
    background-color: var(--border);
    margin: 4px 0;
  }
</style>
