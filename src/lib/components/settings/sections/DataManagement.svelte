<script lang="ts">
  import { onMount } from 'svelte';
  import { settings } from '../../../stores/settings.svelte';
  import { toasts } from '../../../stores/toasts.svelte';
  import { formatError } from '../../../types/errors';
  import { contextTemplates } from '../../../stores/contextTemplates.svelte';
  import { open as openDialog, save as saveDialog } from '@tauri-apps/plugin-dialog';
  import VocabularyDialog from '../../VocabularyDialog.svelte';
  import ContextTemplateDialog from '../../ContextTemplateDialog.svelte';
  import DictionaryDialog from '../../DictionaryDialog.svelte';
  import { getVocabularyCount, importVocabularyJson, exportVocabularyJson } from '../../../api/vocabulary';
  import { importContextTemplatesJson, exportContextTemplatesJson } from '../../../api/contextTemplates';
  import { userDictionary } from '../../../stores/userDictionary.svelte';
  import { sanitizedErr } from '../../../utils/sanitizedErr';

  let vocabDialogOpen = $state(false);
  /** null = the count couldn't be loaded (distinct from a real 0). */
  let vocabCount = $state<[number, number] | null>(null);
  let ctxTemplateDialogOpen = $state(false);
  const ctxTemplateCount = $derived(contextTemplates.list.length);
  let dictDialogOpen = $state(false);
  /** null = the count couldn't be loaded (distinct from a real 0). */
  const dictCount = $derived(userDictionary.count);

  async function loadVocabCount() {
    try {
      vocabCount = await getVocabularyCount();
    } catch (err) {
      console.error('Failed to load vocabulary count:', err);
      vocabCount = null;
    }
  }

  async function handleImportVocabulary() {
    const selected = await openDialog({
      multiple: false,
      title: 'Import Vocabulary JSON',
      filters: [{ name: 'JSON', extensions: ['json'] }],
    });
    if (selected) {
      try {
        const count = await importVocabularyJson(selected as string);
        toasts.success(`Imported ${count} vocabulary entries`);
        await loadVocabCount();
      } catch (err) {
        toasts.error(formatError(err));
      }
    }
  }

  async function handleExportVocabulary() {
    const selected = await saveDialog({
      title: 'Export Vocabulary JSON',
      defaultPath: 'vocabulary.json',
      filters: [{ name: 'JSON', extensions: ['json'] }],
    });
    if (selected) {
      try {
        const count = await exportVocabularyJson(selected);
        toasts.success(`Exported ${count} vocabulary entries`);
      } catch (err) {
        toasts.error(formatError(err));
      }
    }
  }

  function handleVocabDialogClose() {
    vocabDialogOpen = false;
    loadVocabCount();
  }

  async function loadDictCount() {
    try {
      await userDictionary.load();
    } catch (err) {
      console.error('Failed to load dictionary count:', sanitizedErr(err));
    }
  }

  function handleDictDialogClose() {
    dictDialogOpen = false;
  }

  function handleToggleVocabulary() {
    void settings.updateField('vocabulary_enabled', !settings.state.vocabulary_enabled).catch((err) => {
      console.error('Failed to update vocabulary setting:', sanitizedErr(err));
      toasts.error(`Failed to save setting: ${sanitizedErr(err)}`);
    });
  }

  function handleToggleMedicalDict() {
    void settings.updateField('medical_dict_enabled', !settings.state.medical_dict_enabled).catch((err) => {
      console.error('Failed to update medical dictionary setting:', sanitizedErr(err));
      toasts.error(`Failed to save setting: ${sanitizedErr(err)}`);
    });
  }

  async function handleImportCtxTemplates() {
    const selected = await openDialog({
      multiple: false,
      title: 'Import Context Templates JSON',
      filters: [{ name: 'JSON', extensions: ['json'] }],
    });
    if (selected) {
      try {
        const count = await importContextTemplatesJson(selected as string);
        toasts.success(`Imported ${count} context templates`);
        await contextTemplates.load();
      } catch (err) {
        toasts.error(formatError(err));
      }
    }
  }

  async function handleExportCtxTemplates() {
    const selected = await saveDialog({
      title: 'Export Context Templates JSON',
      defaultPath: 'context_templates.json',
      filters: [{ name: 'JSON', extensions: ['json'] }],
    });
    if (selected) {
      try {
        const count = await exportContextTemplatesJson(selected);
        toasts.success(`Exported ${count} context templates`);
      } catch (err) {
        toasts.error(formatError(err));
      }
    }
  }

  function handleCtxTemplateDialogClose() {
    ctxTemplateDialogOpen = false;
  }

  onMount(async () => {
    const results = await Promise.allSettled([loadVocabCount(), contextTemplates.load(), loadDictCount()]);
    const labels = ['loadVocabCount', 'contextTemplates.load', 'loadDictCount'];
    for (const [i, r] of results.entries()) {
      if (r.status === 'rejected') {
        console.error(`DataManagement init: ${labels[i]} failed:`, sanitizedErr(r.reason));
      }
    }
  });
</script>

<h3 class="section-title" style="margin-top: 24px">Custom Vocabulary</h3>
<p class="section-desc">Automatically correct words in transcripts after speech-to-text.</p>

<div class="form-group">
  <label class="toggle-label">
    <input
      type="checkbox"
      checked={settings.state.vocabulary_enabled}
      onchange={handleToggleVocabulary}
    />
    <span>Enable vocabulary corrections</span>
  </label>
</div>

<div class="form-group">
  <span class="form-label">
    {#if vocabCount}{vocabCount[0]} entries ({vocabCount[1]} enabled){:else}Count unavailable{/if}
  </span>
  <div class="vocab-buttons">
    <button class="btn-browse" onclick={() => { vocabDialogOpen = true; }}>Manage Vocabulary</button>
    <button class="btn-browse secondary" onclick={handleImportVocabulary}>Import JSON</button>
    <button class="btn-browse secondary" onclick={handleExportVocabulary}>Export JSON</button>
  </div>
</div>

<h3 class="section-title" style="margin-top: 24px">Context Templates</h3>
<p class="section-desc">Reusable snippets of clinical context that can be applied to the Patient Context field on the Record tab.</p>

<div class="form-group">
  <span class="form-label">{ctxTemplateCount} template{ctxTemplateCount === 1 ? '' : 's'} saved</span>
  <div class="vocab-buttons">
    <button class="btn-browse" onclick={() => { ctxTemplateDialogOpen = true; }}>Manage Templates</button>
    <button class="btn-browse secondary" onclick={handleImportCtxTemplates}>Import JSON</button>
    <button class="btn-browse secondary" onclick={handleExportCtxTemplates}>Export JSON</button>
  </div>
</div>

<h3 class="section-title" style="margin-top: 24px">Spellcheck Dictionary</h3>
<p class="section-desc">Accepted spellings for the in-app spellchecker. Words added here (or via right-click → Add to dictionary in the editor) won't be flagged as misspelled.</p>

<div class="form-group">
  <label class="toggle-label">
    <input
      type="checkbox"
      checked={settings.state.medical_dict_enabled}
      onchange={handleToggleMedicalDict}
    />
    <span>Use bundled medical wordlist (~110,000 terms)</span>
  </label>
  <span class="form-hint">Drug names, anatomy, conditions, and syndromes. Changes apply immediately to open documents.</span>
</div>

<div class="form-group">
  <span class="form-label">
    {#if dictCount === null}Count unavailable{:else}{dictCount} word{dictCount === 1 ? '' : 's'} saved{/if}
  </span>
  <div class="vocab-buttons">
    <button class="btn-browse" onclick={() => { dictDialogOpen = true; }}>Manage Dictionary</button>
  </div>
</div>

<VocabularyDialog open={vocabDialogOpen} onclose={handleVocabDialogClose} />
<ContextTemplateDialog open={ctxTemplateDialogOpen} onclose={handleCtxTemplateDialogClose} />
<DictionaryDialog open={dictDialogOpen} onclose={handleDictDialogClose} />

<style>
  .section-desc {
    font-size: 12px;
    color: var(--text-secondary);
    margin-top: -8px;
  }

  .vocab-buttons {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    margin-top: 4px;
  }

  .btn-browse {
    min-height: 44px;
    flex-shrink: 0;
    padding: 6px 12px;
    font-size: 12px;
    font-weight: 500;
    border-radius: var(--radius-sm);
    cursor: pointer;
    transition: background-color 0.15s ease;
    background-color: var(--accent-solid);
    color: var(--text-inverse);
  }

  .btn-browse:hover {
    background-color: var(--accent-solid-hover);
  }

  /* Secondary actions (Import/Export) — one accent-primary per group. */
  .btn-browse.secondary {
    background-color: transparent;
    color: var(--text-secondary);
    border: 1px solid var(--border);
  }

  .btn-browse.secondary:hover {
    background-color: var(--bg-hover);
    color: var(--text-primary);
  }

  .toggle-label {
    display: inline-flex;
    align-items: center;
    gap: 8px;
    cursor: pointer;
    user-select: none;
    font-size: 13px;
    color: var(--text-secondary);
  }
</style>
