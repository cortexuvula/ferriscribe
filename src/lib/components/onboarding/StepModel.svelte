<script lang="ts">
  import { onMount, onDestroy } from 'svelte';
  import { listen } from '@tauri-apps/api/event';
  import { settings } from '../../stores/settings.svelte';
  import {
    listWhisperModels,
    listCohereModels,
    downloadModel,
    cancelModelDownload,
    type DownloadableModel,
  } from '../../api/models';
  import { reinitProviders } from '../../api/chat';
  import { cohereSupportsLanguage } from '../../types';
  import { formatError } from '../../types/errors';

  interface Props {
    onNext: () => void;
    onBack: () => void;
    onSkip: () => void;
  }
  const { onNext, onBack, onSkip }: Props = $props();

  type LocalEngine = 'whisper' | 'cohere';
  const COHERE_RUNTIME_ID = 'cohere-runtime-v2.0.0';

  const cohereAllowed = $derived(cohereSupportsLanguage(settings.state.language));

  let engine = $state<LocalEngine>(
    settings.state.local_stt_engine === 'cohere' && cohereSupportsLanguage(settings.state.language)
      ? 'cohere'
      : 'whisper',
  );

  let models = $state<DownloadableModel[]>([]);
  let loading = $state(true);
  let loadError = $state<string | null>(null);
  let selectedWhisper = $state(settings.state.whisper_model || 'large-v3-turbo');
  let selectedCohere = $state(settings.state.cohere_model || 'cohere-transcribe-2.0');

  let downloadingModel = $state<string | null>(null);
  let cancelling = $state(false);
  let cancelledByUser = false;
  let downloadProgress = $state<Record<string, { downloaded: number; total: number }>>({});
  let downloadError = $state<string | null>(null);
  let downloadNotice = $state<string | null>(null);

  let undownloadedWarning = $state(false);
  let saving = $state(false);
  let saveError = $state<string | null>(null);

  let progressUnlisten: (() => void) | undefined;
  let disposed = false;
  let loadSeq = 0;

  const selectableModels = $derived(
    engine === 'cohere' ? models.filter((m) => m.id !== COHERE_RUNTIME_ID) : models,
  );
  const cohereRuntime = $derived(
    engine === 'cohere' ? (models.find((m) => m.id === COHERE_RUNTIME_ID) ?? null) : null,
  );
  const selectedId = $derived(engine === 'cohere' ? selectedCohere : selectedWhisper);
  const selectedModel = $derived(selectableModels.find((m) => m.id === selectedId) ?? null);

  const isSelectionReady = $derived.by(() => {
    if (!selectedModel || !selectedModel.downloaded) return false;
    if (engine === 'cohere' && cohereRuntime && !cohereRuntime.downloaded) return false;
    return true;
  });

  function formatSize(bytes: number): string {
    const mb = bytes / (1024 * 1024);
    if (mb >= 1000) {
      return `${(bytes / (1024 * 1024 * 1024)).toFixed(1)} GB`;
    }
    return `${mb.toFixed(0)} MB`;
  }

  function pct(modelId: string): number | null {
    const p = downloadProgress[modelId];
    if (!p || p.total <= 0) return null;
    return Math.min(100, Math.round((p.downloaded / p.total) * 100));
  }

  async function loadModelsFor(targetEngine: LocalEngine) {
    const seq = ++loadSeq;
    loading = true;
    loadError = null;
    try {
      const list =
        targetEngine === 'cohere' ? await listCohereModels() : await listWhisperModels();
      if (disposed || seq !== loadSeq) return;
      models = list;
      const selectable =
        targetEngine === 'cohere' ? list.filter((m) => m.id !== COHERE_RUNTIME_ID) : list;
      if (targetEngine === 'cohere') {
        if (!selectable.find((m) => m.id === selectedCohere) && selectable.length > 0) {
          selectedCohere = selectable[0].id;
        }
      } else if (!selectable.find((m) => m.id === selectedWhisper) && selectable.length > 0) {
        selectedWhisper = selectable[0].id;
      }
    } catch (e) {
      if (disposed || seq !== loadSeq) return;
      models = [];
      loadError = formatError(e);
    } finally {
      if (!disposed && seq === loadSeq) {
        loading = false;
      }
    }
  }

  function switchEngine(next: LocalEngine) {
    if (downloadingModel !== null || saving || next === engine) return;
    if (next === 'cohere' && !cohereAllowed) return;
    engine = next;
    downloadError = null;
    downloadNotice = null;
    undownloadedWarning = false;
    saveError = null;
    void loadModelsFor(next);
  }

  function onModelSelect(value: string) {
    if (engine === 'cohere') {
      selectedCohere = value;
    } else {
      selectedWhisper = value;
    }
    undownloadedWarning = false;
    downloadError = null;
    downloadNotice = null;
    saveError = null;
  }

  async function handleDownload(modelId: string) {
    if (downloadingModel !== null || saving) return;
    downloadingModel = modelId;
    cancelling = false;
    cancelledByUser = false;
    downloadError = null;
    downloadNotice = null;
    undownloadedWarning = false;
    // Clear stale progress for this model before starting/retrying.
    const nextProgress = { ...downloadProgress };
    delete nextProgress[modelId];
    downloadProgress = nextProgress;

    const currentEngine = engine;
    try {
      await downloadModel(modelId);
      if (disposed) return;
      const refreshed =
        currentEngine === 'cohere' ? await listCohereModels() : await listWhisperModels();
      if (disposed || currentEngine !== engine) return;
      models = refreshed;
    } catch (e) {
      if (disposed) return;
      if (cancelledByUser) {
        downloadNotice = 'Download cancelled.';
      } else {
        downloadError = formatError(e);
      }
    } finally {
      if (!disposed) {
        downloadingModel = null;
        cancelling = false;
        cancelledByUser = false;
      }
    }
  }

  async function handleCancelDownload() {
    if (!downloadingModel || cancelling) return;
    cancelling = true;
    cancelledByUser = true;
    try {
      await cancelModelDownload(downloadingModel);
    } catch (e) {
      if (!disposed) {
        downloadError = formatError(e);
      }
    }
  }

  async function saveAndNext() {
    if (saving || downloadingModel !== null) return;
    if (engine === 'cohere' && !cohereAllowed) {
      saveError =
        'Cohere Transcribe does not support the selected transcription language. Choose Whisper or go Back to Language.';
      return;
    }
    if (!loading && !loadError && !isSelectionReady && !undownloadedWarning) {
      undownloadedWarning = true;
      return;
    }
    saving = true;
    saveError = null;
    try {
      await settings.save({
        ...settings.state,
        stt_mode: 'local',
        local_stt_engine: engine,
        ...(engine === 'cohere'
          ? { cohere_model: selectedCohere }
          : { whisper_model: selectedWhisper }),
      });
      // Providers resolve the local STT engine/model at build time — rebuild
      // now that the choice is persisted.
      try {
        await reinitProviders();
      } catch (err) {
        console.error('Failed to reinit providers after transcription model choice:', err);
      }
      if (!disposed) {
        onNext();
      }
    } catch (e) {
      if (!disposed) {
        saveError = formatError(e);
      }
    } finally {
      if (!disposed) {
        saving = false;
      }
    }
  }

  onMount(async () => {
    await loadModelsFor(engine);
    if (disposed) return;
    const un = await listen<{ model_id: string; downloaded_bytes: number; total_bytes: number }>(
      'model-download-progress',
      (event) => {
        if (disposed) return;
        downloadProgress = {
          ...downloadProgress,
          [event.payload.model_id]: {
            downloaded: event.payload.downloaded_bytes,
            total: event.payload.total_bytes,
          },
        };
      },
    );
    if (disposed) un();
    else progressUnlisten = un;
  });

  onDestroy(() => {
    disposed = true;
    progressUnlisten?.();
  });
</script>

<h2>Choose a transcription model</h2>
<p class="hint">
  Audio is transcribed privately on this device. Choose Whisper (works with every language,
  including Auto-detect) or Cohere Transcribe for verbatim medical dictation.
</p>

<div class="engine-group" role="radiogroup" aria-label="Local transcription engine">
  <button
    type="button"
    role="radio"
    aria-checked={engine === 'whisper'}
    class="engine-btn"
    class:active={engine === 'whisper'}
    disabled={downloadingModel !== null || saving}
    onclick={() => switchEngine('whisper')}
  >
    <strong>Whisper</strong>
    <span>All languages · Auto-detect supported</span>
  </button>
  <button
    type="button"
    role="radio"
    aria-checked={engine === 'cohere'}
    class="engine-btn"
    class:active={engine === 'cohere'}
    disabled={!cohereAllowed || downloadingModel !== null || saving}
    onclick={() => switchEngine('cohere')}
  >
    <strong>Cohere Transcribe</strong>
    <span>Fast verbatim dictation · 14 languages</span>
  </button>
</div>

{#if !cohereAllowed}
  <p class="callout warning" role="status">
    Cohere Transcribe requires an explicit supported language (Auto-detect and Hindi are
    unavailable). Use Whisper, or go Back to Language to choose a supported language.
  </p>
{/if}

{#if loading}
  <p class="hint" role="status">Loading models…</p>
{:else if loadError}
  <div class="load-error" role="alert">
    <p class="error-detail">Could not load transcription models: {loadError}</p>
    <button
      type="button"
      class="btn-secondary"
      onclick={() => void loadModelsFor(engine)}
      disabled={saving}
    >
      Retry
    </button>
  </div>
{:else if selectableModels.length === 0}
  <div class="load-error" role="alert">
    <p class="error-detail">No downloadable models were returned.</p>
    <button
      type="button"
      class="btn-secondary"
      onclick={() => void loadModelsFor(engine)}
      disabled={saving}
    >
      Retry
    </button>
  </div>
{:else}
  {#if engine === 'cohere' && cohereRuntime}
    <div class="runtime-row">
      <div class="runtime-info">
        <strong>Required Cohere runtime</strong>
        <span class="model-size">{formatSize(cohereRuntime.size_bytes)}</span>
      </div>
      <div class="model-meta">
        {#if cohereRuntime.downloaded}
          <span class="model-ok">✓ Installed</span>
        {:else if downloadingModel === cohereRuntime.id}
          <span class="model-progress">Downloading… {pct(cohereRuntime.id) ?? 0}%</span>
          <button
            type="button"
            class="btn-cancel"
            disabled={cancelling}
            onclick={handleCancelDownload}
          >
            {cancelling ? 'Cancelling…' : 'Cancel'}
          </button>
        {:else}
          <button
            type="button"
            class="btn-download"
            disabled={downloadingModel !== null || saving}
            onclick={() => void handleDownload(cohereRuntime.id)}
          >
            Download runtime
          </button>
        {/if}
      </div>
    </div>
  {/if}

  <div class="field">
    <label for="ob-model">{engine === 'cohere' ? 'Cohere model' : 'Whisper model'}</label>
    <select
      id="ob-model"
      value={selectedId}
      disabled={downloadingModel !== null || saving}
      onchange={(e) => onModelSelect((e.currentTarget as HTMLSelectElement).value)}
    >
      {#each selectableModels as m (m.id)}
        <option value={m.id}>{m.id} — {m.description}</option>
      {/each}
    </select>
  </div>

  {#if selectedModel}
    <div class="model-row">
      <div class="model-meta">
        <span class="model-size">{formatSize(selectedModel.size_bytes)}</span>
        {#if selectedModel.downloaded}
          <span class="model-ok">✓ Downloaded</span>
        {:else if downloadingModel === selectedModel.id}
          <span class="model-progress">Downloading… {pct(selectedModel.id) ?? 0}%</span>
          <button
            type="button"
            class="btn-cancel"
            disabled={cancelling}
            onclick={handleCancelDownload}
          >
            {cancelling ? 'Cancelling…' : 'Cancel'}
          </button>
        {:else}
          <button
            type="button"
            class="btn-download"
            disabled={downloadingModel !== null || saving}
            onclick={() => void handleDownload(selectedModel.id)}
          >
            Download
          </button>
        {/if}
      </div>
    </div>
  {/if}
{/if}

{#if downloadNotice}
  <p class="hint" role="status">{downloadNotice}</p>
{/if}
{#if downloadError}
  <p class="error-detail" role="alert">Download failed: {downloadError}</p>
{/if}

{#if undownloadedWarning}
  <div class="callout warning" role="alert">
    {#if engine === 'cohere' && cohereRuntime && !cohereRuntime.downloaded}
      The required Cohere runtime or selected model isn't downloaded yet — local transcription
      won't work until both are downloaded here or in Settings → Audio. Click
      <strong>Continue anyway</strong> to proceed without downloading now.
    {:else}
      This model isn't downloaded yet — local transcription won't work until you download it here
      or in Settings → Audio. Click <strong>Continue anyway</strong> to proceed without
      downloading now.
    {/if}
  </div>
{/if}

{#if saveError}
  <p class="error-detail" role="alert">{saveError}</p>
{/if}

<div class="actions">
  <button
    type="button"
    class="btn-secondary"
    onclick={onBack}
    disabled={downloadingModel !== null || saving}
  >
    ← Back
  </button>
  <div class="actions-right">
    <button
      type="button"
      class="btn-skip"
      onclick={onSkip}
      disabled={downloadingModel !== null || saving}
    >
      Skip for now
    </button>
    <button
      type="button"
      class="btn-primary"
      onclick={saveAndNext}
      disabled={downloadingModel !== null || saving}
    >
      {#if downloadingModel}
        Downloading…
      {:else if saving}
        Saving…
      {:else if undownloadedWarning}
        Continue anyway →
      {:else}
        Next →
      {/if}
    </button>
  </div>
</div>

<style>
  h2 {
    font-size: 18px;
    font-weight: 600;
    margin: 0 0 4px;
    color: var(--text-primary);
  }
  .hint {
    font-size: 13px;
    color: var(--text-secondary);
    margin: 0 0 14px;
    line-height: 1.5;
  }
  .engine-group {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 8px;
    margin-bottom: 14px;
  }
  .engine-btn {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 2px;
    text-align: left;
    padding: 10px 12px;
    background-color: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    color: var(--text-primary);
    cursor: pointer;
    transition: border-color 0.15s ease, background-color 0.15s ease, box-shadow 0.15s ease;
  }
  .engine-btn strong {
    font-size: 13px;
  }
  .engine-btn span {
    font-size: 11px;
    color: var(--text-secondary);
  }
  .engine-btn.active {
    border-color: var(--accent);
    background-color: var(--accent-light);
    box-shadow: 0 0 0 1px var(--accent);
  }
  .engine-btn:hover:not(:disabled) {
    border-color: var(--accent);
  }
  .engine-btn:hover:not(:disabled):not(.active) {
    background-color: var(--bg-hover);
  }
  .engine-btn:disabled {
    opacity: 0.55;
    cursor: not-allowed;
  }
  .callout.warning {
    padding: 10px 12px;
    margin: 0 0 12px;
    border-radius: var(--radius-md);
    background-color: var(--warning-bg);
    color: var(--warning-text);
    border: 1px solid color-mix(in srgb, var(--warning) 45%, var(--border));
    font-size: 12px;
    line-height: 1.45;
  }
  .load-error {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 8px;
    margin-bottom: 12px;
  }
  .runtime-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    padding: 8px 10px;
    margin-bottom: 12px;
    background-color: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    flex-wrap: wrap;
  }
  .runtime-info {
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: 12px;
    color: var(--text-primary);
  }
  .field {
    display: flex;
    flex-direction: column;
    gap: 4px;
    margin-bottom: 12px;
  }
  label {
    font-size: 11px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--text-secondary);
  }
  select {
    height: 32px;
    padding: 0 28px 0 10px;
    font-size: 13px;
    color: var(--text-primary);
    background-color: var(--bg-input);
    border: 1px solid var(--border-input);
    border-radius: var(--radius-sm);
  }
  select:focus {
    border-color: var(--border-focus);
  }
  .model-row {
    padding: 8px 0;
  }
  .model-meta {
    display: flex;
    align-items: center;
    gap: 10px;
    flex-wrap: wrap;
  }
  .model-size {
    font-size: 12px;
    color: var(--text-secondary);
  }
  .model-ok {
    font-size: 12px;
    color: var(--success-text);
    font-weight: 500;
  }
  .model-progress {
    font-size: 12px;
    color: var(--accent);
    font-weight: 500;
  }
  .btn-download {
    padding: 5px 12px;
    font-size: 12px;
    font-weight: 500;
    color: var(--accent-hover);
    background-color: var(--accent-light);
    border: 1px solid var(--accent);
    border-radius: var(--radius-sm);
    cursor: pointer;
    transition: background-color 0.15s ease, color 0.15s ease;
  }
  .btn-download:hover:not(:disabled) {
    background-color: var(--accent-solid);
    color: var(--text-inverse);
  }
  .btn-download:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }
  .btn-cancel {
    padding: 4px 10px;
    font-size: 12px;
    font-weight: 500;
    color: var(--danger-text);
    background-color: var(--danger-bg);
    border: 1px solid var(--danger);
    border-radius: var(--radius-sm);
    cursor: pointer;
  }
  .btn-cancel:hover:not(:disabled) {
    background-color: var(--danger-solid);
    color: var(--text-inverse);
  }
  .btn-cancel:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }
  .error-detail {
    font-size: 12px;
    color: var(--danger-text);
    margin: 0 0 10px;
  }
  .actions {
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: 10px;
    margin-top: 16px;
    flex-wrap: wrap;
  }
  .actions-right {
    display: flex;
    align-items: center;
    gap: 10px;
  }
  .btn-secondary {
    padding: 8px 16px;
    font-size: 13px;
    font-weight: 500;
    color: var(--text-primary);
    background-color: transparent;
    border: 1px solid var(--border-input);
    border-radius: var(--radius-sm);
    cursor: pointer;
  }
  .btn-secondary:hover:not(:disabled) {
    border-color: var(--accent);
    background-color: var(--bg-hover);
  }
  .btn-secondary:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }
  .btn-skip {
    padding: 6px 10px;
    font-size: 12px;
    color: var(--text-secondary);
    background: none;
    border: none;
    cursor: pointer;
    text-decoration: underline;
  }
  .btn-skip:hover:not(:disabled) {
    color: var(--text-primary);
  }
  .btn-skip:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }
  .btn-primary {
    padding: 8px 20px;
    font-size: 13px;
    font-weight: 600;
    color: var(--text-inverse);
    background-color: var(--accent-solid);
    border: none;
    border-radius: var(--radius-sm);
    cursor: pointer;
  }
  .btn-primary:hover:not(:disabled) {
    background-color: var(--accent-solid-hover);
  }
  .btn-primary:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }
</style>
