<script lang="ts">
  import { open } from '@tauri-apps/plugin-dialog';
  import { settings } from '../../stores/settings.svelte';
  import { formatError } from '../../types/errors';

  interface Props {
    isLastStep?: boolean;
    onNext?: () => void;
    onFinish?: () => Promise<void>;
    onBack: () => void;
    finishing?: boolean;
    finishError?: string | null;
  }
  const {
    isLastStep = false,
    onNext,
    onFinish,
    onBack,
    finishing = false,
    finishError = null,
  }: Props = $props();

  let storagePath = $state(settings.state.storage_path);
  let saving = $state(false);
  let localError = $state<string | null>(null);

  const busy = $derived(saving || finishing);
  const display = $derived(storagePath || 'Default (application data)');
  const activeError = $derived(localError || finishError);

  async function browse() {
    if (busy) return;
    localError = null;
    try {
      const selected = await open({ directory: true });
      if (typeof selected === 'string') {
        storagePath = selected;
      }
    } catch (e) {
      localError = `Could not open folder picker: ${formatError(e)}`;
    }
  }

  function resetToDefault() {
    if (busy) return;
    localError = null;
    storagePath = null;
  }

  async function submit() {
    if (busy) return;
    saving = true;
    localError = null;
    try {
      if (storagePath !== settings.state.storage_path) {
        await settings.updateField('storage_path', storagePath);
      }
      if (isLastStep) {
        await onFinish?.();
      } else {
        onNext?.();
      }
    } catch (e) {
      localError = formatError(e);
    } finally {
      saving = false;
    }
  }
</script>

<h2>Where should audio recordings be saved?</h2>
<p class="hint">
  This folder stores <strong>encrypted audio recordings only</strong>. Transcripts,
  SOAP notes, and clinical documents stay in FerriScribe's encrypted local database
  inside application data (configured separately under Backup).
</p>

<div class="folder-row">
  <code class="folder-path">{display}</code>
  <div class="folder-actions">
    <button type="button" class="btn-secondary" onclick={browse} disabled={busy}>
      Choose folder…
    </button>
    {#if storagePath}
      <button type="button" class="btn-secondary" onclick={resetToDefault} disabled={busy}>
        Reset to default
      </button>
    {/if}
  </div>
</div>

{#if activeError}
  <p class="finish-error" role="alert">{activeError}</p>
{/if}

<div class="actions">
  <button type="button" class="btn-back" onclick={onBack} disabled={busy}>← Back</button>
  <button type="button" class="btn-primary" onclick={submit} disabled={busy}>
    {#if isLastStep}
      {busy ? 'Finishing…' : 'Done — start using FerriScribe'}
    {:else}
      {busy ? 'Saving…' : 'Next →'}
    {/if}
  </button>
</div>

<style>
  h2 { font-size: 18px; font-weight: 600; margin: 0 0 4px; color: var(--text-primary); }
  .hint { font-size: 13px; color: var(--text-secondary); margin: 0 0 16px; line-height: 1.5; }
  .hint strong { color: var(--text-primary); }
  .folder-row { display: flex; flex-direction: column; gap: 10px; margin-bottom: 18px; }
  .folder-path {
    font-size: 12px;
    font-family: var(--font-mono);
    padding: 9px 11px;
    background-color: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    color: var(--text-primary);
    word-break: break-all;
  }
  .folder-actions { display: flex; flex-wrap: wrap; gap: 8px; }
  .btn-secondary {
    padding: 6px 14px;
    font-size: 12px;
    font-weight: 500;
    color: var(--text-primary);
    background-color: transparent;
    border: 1px solid var(--border-input);
    border-radius: var(--radius-sm);
    cursor: pointer;
  }
  .btn-secondary:hover:not(:disabled) {
    background-color: var(--bg-hover);
    border-color: var(--accent);
  }
  .finish-error {
    font-size: 12px;
    color: var(--danger-text);
    background-color: var(--danger-bg);
    border: 1px solid color-mix(in srgb, var(--danger) 40%, var(--border));
    padding: 8px 10px;
    border-radius: var(--radius-sm);
    margin: 0 0 12px;
  }
  .actions {
    display: flex;
    flex-wrap: wrap;
    justify-content: space-between;
    align-items: center;
    gap: 10px;
    margin-top: 16px;
  }
  .btn-back {
    padding: 8px 14px;
    font-size: 13px;
    font-weight: 500;
    color: var(--text-primary);
    background-color: transparent;
    border: 1px solid var(--border-input);
    border-radius: var(--radius-sm);
    cursor: pointer;
  }
  .btn-back:hover:not(:disabled) {
    background-color: var(--bg-hover);
    border-color: var(--accent);
  }
  .btn-primary {
    padding: 10px 20px;
    font-size: 13px;
    font-weight: 600;
    color: var(--text-inverse);
    background-color: var(--accent-solid);
    border: none;
    border-radius: var(--radius-sm);
    cursor: pointer;
    transition: background-color 0.15s ease;
  }
  .btn-primary:hover:not(:disabled) { background-color: var(--accent-solid-hover); }
  .btn-primary:disabled { opacity: 0.6; cursor: not-allowed; }
</style>
