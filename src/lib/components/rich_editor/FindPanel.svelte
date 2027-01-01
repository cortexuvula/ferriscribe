<!-- src/lib/components/rich_editor/FindPanel.svelte -->
<script lang="ts">
  import type { Editor } from '@tiptap/core';

  interface Props {
    editor: Editor | null;
    open: boolean;
    readonly?: boolean;
    onClose: () => void;
  }

  const { editor, open, readonly = false, onClose }: Props = $props();

  let findText = $state('');
  let replaceText = $state('');
  let caseSensitive = $state(false);
  let showReplace = $state(false);
  let findInput: HTMLInputElement | null = $state(null);

  $effect(() => {
    if (open && findInput) {
      findInput.focus();
      findInput.select();
    }
  });

  let hasAppliedSearch = false;

  // When the panel is closed, clear search/replace terms and reset the match
  // index to remove highlight decorations (skipping redundant mount-time
  // dispatches when the panel starts closed with no active search).
  // Reset the match index whenever the query or case-sensitivity changes so
  // a new search starts at match 0 instead of inheriting a prior resultIndex.
  $effect(() => {
    if (!editor) return;
    if (!open) {
      if (hasAppliedSearch) {
        hasAppliedSearch = false;
        editor.chain().resetIndex().setSearchTerm('').setReplaceTerm('').run();
      }
      return;
    }
    hasAppliedSearch = true;
    editor.chain().resetIndex().setSearchTerm(findText).setCaseSensitive(caseSensitive).run();
  });

  // Keep replaceTerm synced independently so editing the Replace input does
  // not reset the currently selected match index.
  $effect(() => {
    if (!editor || !open) return;
    editor.commands.setReplaceTerm(replaceText);
  });

  // If we're in readonly, never show the Replace row.
  $effect(() => {
    if (readonly && showReplace) showReplace = false;
  });

  function next() {
    if (!editor || !findText) return;
    editor.commands.nextSearchResult();
  }
  function prev() {
    if (!editor || !findText) return;
    editor.commands.previousSearchResult();
  }
  function replaceOne() {
    if (!editor || !findText || readonly) return;
    editor.commands.replace();
  }
  function replaceAll() {
    if (!editor || !findText || readonly) return;
    editor.commands.replaceAll();
  }

  function onKey(e: KeyboardEvent) {
    if (e.key === 'Escape') {
      e.preventDefault();
      onClose();
    } else if (e.key === 'Enter') {
      e.preventDefault();
      if (e.shiftKey) prev(); else next();
    }
  }
</script>

{#if open}
  <div class="find-panel" role="dialog" aria-label="Find and Replace">
    <div class="row">
      <input
        bind:this={findInput}
        bind:value={findText}
        type="text"
        placeholder="Find"
        aria-label="Find text"
        onkeydown={onKey}
      />
      <button type="button" aria-label="Previous match" title="Previous match (Shift+Enter)" onclick={prev}>↑</button>
      <button type="button" aria-label="Next match" title="Next match (Enter)" onclick={next}>↓</button>
      <label class="opt" title="Match case">
        <input type="checkbox" bind:checked={caseSensitive} /> Aa
      </label>
      {#if !readonly}
        <button type="button" class:active={showReplace}
          aria-label="Toggle replace row" aria-expanded={showReplace} title="Toggle replace"
          onclick={() => (showReplace = !showReplace)}>Replace</button>
      {/if}
      <button type="button" aria-label="Close find panel" title="Close (Esc)" onclick={onClose}>✕</button>
    </div>
    {#if showReplace && !readonly}
      <div class="row">
        <input
          bind:value={replaceText}
          type="text"
          placeholder="Replace with"
          aria-label="Replace text"
          onkeydown={onKey}
        />
        <button type="button" onclick={replaceOne}>Apply</button>
        <button type="button" onclick={replaceAll}>All</button>
      </div>
    {/if}
  </div>
{/if}

<style>
  .find-panel {
    position: absolute;
    top: 8px;
    right: 16px;
    z-index: 10;
    background: var(--bg-card);
    border: 1px solid var(--border);
    border-radius: 6px;
    padding: 6px 8px;
    box-shadow: var(--shadow-md);
    display: flex;
    flex-direction: column;
    gap: 4px;
  }
  .row { display: flex; align-items: center; gap: 6px; }
  .row > * { flex-shrink: 0; }
  .row input[type="text"] {
    background: var(--bg-primary);
    color: var(--text-primary);
    border: 1px solid var(--border);
    border-radius: 4px;
    padding: 3px 6px;
    font-size: 13px;
    width: 180px;
  }
  .row button {
    background: transparent;
    color: var(--text-primary);
    border: 1px solid var(--border);
    border-radius: 4px;
    padding: 2px 8px;
    font-size: 12px;
    cursor: pointer;
    white-space: nowrap;
  }
  .row button:hover { background-color: var(--bg-hover); }
  .row button.active {
    background-color: var(--accent-solid);
    color: var(--text-inverse);
    border-color: var(--accent-solid);
  }
  .row button.active:hover {
    background-color: var(--accent-solid-hover);
    border-color: var(--accent-solid-hover);
  }
  .opt {
    font-size: 12px;
    display: flex;
    align-items: center;
    gap: 4px;
    padding: 0 4px;
    user-select: none;
  }
  .opt input[type="checkbox"] { margin: 0; }
</style>
