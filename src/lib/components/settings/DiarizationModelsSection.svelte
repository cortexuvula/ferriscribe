<script lang="ts">
  import ModelList from './ModelList.svelte';
  import type { DownloadableModel as WhisperModelInfo } from '../../api/models';
  import { partitionDiarizationModels } from '../../utils/diarizationModels';

  interface Props {
    pyannoteModels: WhisperModelInfo[];
    downloadingModels: Set<string>;
    downloadProgress: Record<string, { downloaded: number; total: number }>;
    onDownload: (modelId: string) => Promise<void> | void;
    onDownloadPack?: (modelIds: string[]) => Promise<void>;
    onDelete: (modelId: string) => Promise<void> | void;
    formatBytes: (bytes: number) => string;
  }

  const {
    pyannoteModels,
    downloadingModels,
    downloadProgress,
    onDownload,
    onDownloadPack,
    onDelete,
    formatBytes,
  }: Props = $props();

  const partition = $derived(partitionDiarizationModels(pyannoteModels));
  const missingCommunity1Ids = $derived(
    partition.community1.filter((model) => !model.downloaded).map((model) => model.id),
  );
  const community1TotalBytes = $derived(
    partition.community1.reduce((sum, model) => sum + model.size_bytes, 0),
  );
  const legacyDownloadedCount = $derived(
    partition.legacy.filter((model) => model.downloaded).length,
  );

  let packDownloading = $state(false);

  async function handleDownloadCommunity1Pack() {
    if (packDownloading || downloadingModels.size > 0 || missingCommunity1Ids.length === 0) return;
    const toDownload = [...missingCommunity1Ids];
    packDownloading = true;
    try {
      if (onDownloadPack) {
        await onDownloadPack(toDownload);
      } else {
        for (const modelId of toDownload) {
          await onDownload(modelId);
        }
      }
    } finally {
      packDownloading = false;
    }
  }
</script>

<p class="form-hint">Diarization runs on this machine regardless of STT mode, and only when “Identify speakers” is enabled (off by default) — install either the recommended Community-1 pack or the legacy Pyannote 3.0 models below for speaker labels.</p>

<div class="engine-status-row">
  <span class="form-label">Active diarization engine</span>
  <span
    class="engine-badge"
    class:engine-community1={partition.activeEngine === 'community-1'}
    class:engine-legacy={partition.activeEngine === 'pyannote-3.0'}
    class:engine-none={partition.activeEngine === 'none'}
    data-testid="diarization-engine-badge"
  >
    {#if partition.activeEngine === 'community-1'}
      Community-1 (VBx)
    {:else if partition.activeEngine === 'pyannote-3.0'}
      Pyannote 3.0 (Legacy)
    {:else}
      Not installed
    {/if}
  </span>
</div>

{#if partition.community1.length > 0}
  <div class="form-group pack-section" data-testid="community1-pack-section">
    <div class="pack-header">
      <div class="pack-title-group">
        <span class="form-label">Community-1 (VBx) — Recommended</span>
        <span class="pack-meta">
          {formatBytes(community1TotalBytes)} total · CC-BY-4.0
        </span>
      </div>
      {#if missingCommunity1Ids.length > 0}
        <button
          type="button"
          class="btn-download-pack"
          onclick={handleDownloadCommunity1Pack}
          disabled={packDownloading || downloadingModels.size > 0}
        >
          {packDownloading ? 'Downloading Community-1 Pack…' : 'Download Community-1 Pack'}
        </button>
      {/if}
    </div>
    <span class="form-hint">
      Higher-accuracy speaker diarization with VBx clustering and overlap handling. Attribution: derived from pyannote/speaker-diarization-community-1 (pyannoteAI, licensed under CC-BY-4.0).
    </span>
    <ModelList
      models={partition.community1}
      {downloadingModels}
      {downloadProgress}
      {onDownload}
      {onDelete}
      {formatBytes}
    />
  </div>
{/if}

{#if partition.legacy.length > 0}
  {#if partition.community1.length > 0}
    <details class="legacy-disclosure" data-testid="legacy-pyannote-section">
      <summary class="legacy-summary">
        <span>Legacy Pyannote 3.0 models</span>
        <span class="legacy-summary-hint">
          {#if partition.legacyReady}
            {partition.community1Ready
              ? 'Installed · superseded by Community-1'
              : 'Installed · active fallback'}
          {:else if legacyDownloadedCount > 0}
            Partially installed ({legacyDownloadedCount}/{partition.legacy.length})
          {:else}
            Not installed
          {/if}
        </span>
      </summary>
      <div class="legacy-body">
        <span class="form-hint">
          Earlier segmentation 3.0 and WeSpeaker CAM++ models. Existing installs keep working automatically, or you can delete them safely once Community-1 (VBx) is installed.
        </span>
        <ModelList
          models={partition.legacy}
          {downloadingModels}
          {downloadProgress}
          {onDownload}
          {onDelete}
          {formatBytes}
        />
      </div>
    </details>
  {:else}
    <div class="form-group">
      <span class="form-label">Diarization Models (Speaker Identification)</span>
      <span class="form-hint">All models in the set are required for speaker diarization. Without them — or with speaker identification off (the default) — transcripts will not have speaker labels.</span>
      <ModelList
        models={partition.legacy}
        {downloadingModels}
        {downloadProgress}
        {onDownload}
        {onDelete}
        {formatBytes}
      />
    </div>
  {/if}
{/if}

<style>
  .form-group {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }

  .engine-status-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 8px 10px;
    background-color: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    margin: 8px 0;
  }

  .engine-badge {
    font-size: 11px;
    font-weight: 600;
    padding: 2px 8px;
    border-radius: var(--radius-sm);
    border: 1px solid var(--border);
    white-space: nowrap;
  }

  .engine-community1 {
    color: var(--success-text);
    background-color: var(--success-bg);
    border-color: color-mix(in srgb, var(--success) 35%, transparent);
  }

  .engine-legacy {
    color: var(--warning-text);
    background-color: var(--warning-bg);
    border-color: color-mix(in srgb, var(--warning) 35%, transparent);
  }

  .engine-none {
    color: var(--text-secondary);
    background-color: var(--bg-tertiary);
    border-color: var(--border);
  }

  .pack-section {
    margin-top: 8px;
  }

  .pack-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    flex-wrap: wrap;
  }

  .pack-title-group {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }

  .pack-meta {
    font-size: 11px;
    color: var(--text-secondary);
  }

  .btn-download-pack {
    padding: 5px 12px;
    font-size: 12px;
    font-weight: 500;
    background-color: var(--accent-solid);
    color: var(--text-inverse);
    border: none;
    border-radius: var(--radius-sm);
    cursor: pointer;
    transition: background-color 0.15s ease;
    white-space: nowrap;
  }

  .btn-download-pack:hover:not(:disabled) {
    background-color: var(--accent-solid-hover);
  }

  .btn-download-pack:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  .legacy-disclosure {
    margin-top: 10px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    padding: 6px 10px;
    background-color: var(--bg-secondary);
  }

  .legacy-summary {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    font-size: 12px;
    font-weight: 500;
    color: var(--text-secondary);
    cursor: pointer;
    user-select: none;
  }

  .legacy-summary-hint {
    font-size: 11px;
    font-weight: 400;
    color: var(--text-secondary);
  }

  .legacy-body {
    display: flex;
    flex-direction: column;
    gap: 8px;
    margin-top: 8px;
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
