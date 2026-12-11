<script lang="ts">
  import { onMount } from 'svelte';
  import { invoke } from '@tauri-apps/api/core';
  import ReviewLayout from './ReviewLayout.svelte';
  import ExportDialog from './ExportDialog.svelte';
  import Callout from '../Callout.svelte';

  type Generation = {
    id: string;
    ai_model: string;
  };

  const { onchange }: { onchange: () => void } = $props();

  // The toolbar shows distinct models from the promoted set. We do a single
  // separate fetch here (paginated, model field only) — this is cheap and
  // keeps ReviewLayout free of toolbar concerns.
  let allPromoted: Generation[] = $state([]);
  let total = $state(0);
  let showExport = $state(false);
  let successMessage: string | null = $state(null);

  async function loadModels() {
    try {
      const page = await invoke<{ items: Generation[]; total: number }>(
        'training_corpus_list',
        { status: 'promoted', limit: 200, offset: 0 },
      );
      allPromoted = page.items;
      total = page.total;
    } catch {
      allPromoted = [];
      total = 0;
    }
  }

  function distinctModels(): string[] {
    return Array.from(new Set(allPromoted.map((g) => g.ai_model))).sort();
  }

  function onChildChange() {
    loadModels();
    onchange?.();
  }

  onMount(loadModels);
</script>

<div class="promoted-wrap">
  <div class="promoted-toolbar">
    <button type="button" class="btn-export" onclick={() => (showExport = true)} disabled={total === 0}>
      Export training corpus…
    </button>
    {#if successMessage}
      <div class="success-banner">
        <Callout kind="success" role="status">{successMessage}</Callout>
      </div>
    {/if}
  </div>

  <ReviewLayout mode="promoted" onchange={onChildChange} />
</div>

{#if showExport}
  <ExportDialog
    promotedCount={total}
    availableModels={distinctModels()}
    onclose={() => (showExport = false)}
    onsuccess={(dir, pairs, warnings) => {
      showExport = false;
      successMessage =
        `Exported ${pairs} pair${pairs === 1 ? '' : 's'} to ${dir}` +
        (warnings > 0 ? ` (${warnings} row${warnings === 1 ? '' : 's'} excluded for residual PHI — see manifest.json)` : '');
    }}
  />
{/if}

<style>
  .promoted-wrap { display: flex; flex-direction: column; gap: 0.5rem; }
  .promoted-toolbar { display: flex; align-items: center; gap: 0.75rem; padding: 0.25rem 0; flex-wrap: wrap; }
  .btn-export {
    padding: 0.4rem 0.9rem;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--bg-secondary);
    color: var(--text-primary);
    cursor: pointer;
  }
  .btn-export:hover:not(:disabled) {
    background: var(--bg-hover);
  }
  .success-banner { flex: 1; min-width: 240px; }
</style>
