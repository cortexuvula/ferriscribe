<script lang="ts">
  import { onMount, onDestroy } from 'svelte';
  import { listCohereModels, downloadModel, deleteModel, type DownloadableModel } from '../../api/models';
  import { reinitProviders } from '../../api/chat';
  import { settings } from '../../stores/settings.svelte';
  import { confirmDialog } from '../../stores/confirm.svelte';
  import { formatError } from '../../types/errors';
  import { listen, type UnlistenFn } from '@tauri-apps/api/event';
  import Callout from './Callout.svelte';
  import ModelList from './ModelList.svelte';

  let { cleanupOnly = false }: { cleanupOnly?: boolean } = $props();
  let models = $state<DownloadableModel[]>([]);
  let loading = $state(true);
  let busy = $state('');
  let error = $state('');
  let downloadProgress = $state<Record<string, { downloaded: number; total: number }>>({});
  // ModelList blocks all downloads while this Set is nonempty. Selection and
  // deletion use non-catalog IDs to block buttons without showing progress.
  const downloadingModels = $derived(new Set(busy ? [busy] : []));
  const visibleModels = $derived(models.filter((model) => !cleanupOnly || model.downloaded).map((model) =>
    model.id === 'cohere-runtime-v2.0.0' ? { ...model, description: `Required · ${model.description}` } : model));
  const cohereModelIds = ['cohere-transcribe-2.0', 'cohere-transcribe-2.0-nano'];
  let disposed = false;
  let unlisten: UnlistenFn | undefined;

  function active(model: DownloadableModel): boolean {
    return settings.state.stt_mode === 'local' && settings.state.local_stt_engine === 'cohere'
      && (model.id === settings.state.cohere_model || model.id === 'cohere-runtime-v2.0.0');
  }

  const missingRuntime = $derived(!loading && !cleanupOnly
    && models.some((model) => model.id !== 'cohere-runtime-v2.0.0' && model.downloaded)
    && !models.some((model) => model.id === 'cohere-runtime-v2.0.0' && model.downloaded));

  function formatBytes(bytes: number): string {
    if (bytes < 1024) return `${bytes} B`;
    if (bytes < 1048576) return `${(bytes / 1024).toFixed(0)} KB`;
    if (bytes < 1073741824) return `${(bytes / 1048576).toFixed(0)} MB`;
    return `${(bytes / 1073741824).toFixed(1)} GB`;
  }

  async function refresh() {
    loading = true;
    try {
      models = [...await listCohereModels()].sort((a, b) =>
        Number(b.id === 'cohere-runtime-v2.0.0') - Number(a.id === 'cohere-runtime-v2.0.0'));
    } finally { loading = false; }
  }
  onMount(async () => {
    try {
      await refresh();
      const un = await listen<{ model_id: string; downloaded_bytes: number; total_bytes: number }>('model-download-progress', ({ payload }) => {
        if (payload.model_id === busy) {
          downloadProgress = { ...downloadProgress, [payload.model_id]: { downloaded: payload.downloaded_bytes, total: payload.total_bytes } };
        }
      });
      if (disposed) un(); else unlisten = un;
    } catch (e) { error = formatError(e); }
  });
  onDestroy(() => { disposed = true; unlisten?.(); });

  async function changeModel(e: Event) {
    if (loading || busy) return;
    busy = 'selection'; error = '';
    try {
      await settings.updateField('cohere_model', (e.target as HTMLSelectElement).value);
      await reinitProviders();
    } catch (e) { error = formatError(e); }
    finally { busy = ''; }
  }
  async function action(model: DownloadableModel, remove: boolean) {
    if (busy || (remove && active(model))) return;
    if (remove && !await confirmDialog({ title: 'Delete model?', message: `Delete ${model.description}? You can download it again later.`, confirmLabel: 'Delete', danger: true })) return;
    busy = remove ? `delete:${model.id}` : model.id;
    error = '';
    downloadProgress = {};
    try {
      if (remove) await deleteModel(model.id); else await downloadModel(model.id);
      await refresh();
    } catch (e) { error = formatError(e); }
    finally { busy = ''; }
  }
  async function handleDownload(modelId: string) {
    const model = models.find((model) => model.id === modelId);
    if (model) await action(model, false);
  }

  async function handleDelete(modelId: string) {
    const model = models.find((model) => model.id === modelId);
    if (model) await action(model, true);
  }
</script>

{#if !cleanupOnly}
<div class="form-group">
  <label for="cohere-model" class="form-label">Cohere Model</label>
  <select id="cohere-model" value={settings.state.cohere_model} disabled={loading || !!busy} onchange={changeModel}>
    {#each cohereModelIds as modelId (modelId)}
      {@const model = models.find((model) => model.id === modelId)}
      <option value={modelId}>
        {modelId}{model ? ` (${formatBytes(model.size_bytes)}) ${model.downloaded ? '' : '- not downloaded'}` : loading ? ' - loading…' : ' - not downloaded'}
      </option>
    {/each}
  </select>
  <span class="form-hint">Cohere runs locally in verbatim mode with word timestamps. Choose a supported transcription language above. Runtime and model downloads come from GitHub and Hugging Face.</span>
</div>
{/if}

{#if !cleanupOnly || loading || visibleModels.length > 0}
<div class="form-group">
  <span class="form-label">{cleanupOnly ? 'Installed Cohere Transcribe files' : 'Runtime & Model Management'}</span>
  {#if loading}<span class="form-hint" role="status">Loading Cohere runtime and models…</span>{/if}
  <ModelList
    models={visibleModels}
    {downloadingModels}
    {downloadProgress}
    onDownload={handleDownload}
    onDelete={handleDelete}
    {formatBytes}
    isDeleteDisabled={(m) => !!busy || active(m)}
    deleteDisabledTitle="Cannot delete the active model or its required runtime — switch engines or models first"
  />
  {#if missingRuntime}<Callout kind="warning">Cohere runtime is not installed yet — download the runtime above before recording.</Callout>{/if}
  {#if error}<Callout kind="danger">{error}</Callout>{/if}
</div>
{/if}

<style>
  .form-group {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }

  .form-label {
    font-size: 13px;
    font-weight: 500;
    color: var(--text-secondary);
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .form-hint {
    font-size: 11px;
    color: var(--text-secondary);
  }
</style>
