<script lang="ts">
  import { onMount, onDestroy } from 'svelte';
  import { invoke } from '@tauri-apps/api/core';
  import { audio } from '../stores/audio.svelte';
  import { translation } from '../stores/translation.svelte';
  import { settings } from '../stores/settings.svelte';
  import { remoteAi } from '../stores/remoteAi.svelte';
  import { backupStatusStore } from '../stores/backupStatus.svelte';
  import { settingsNav } from '../stores/settingsNav.svelte';
  import { classifyBackupHealth } from '../api/backup';
  import { isBackupConfigured } from '../utils/backupNudge';
  import { formatDuration } from '../utils/format';
  import EndpointHealthPill from './EndpointHealthPill.svelte';

  type Props = {
    onopenSettings: (target: 'models' | 'audio') => void;
  };
  const { onopenSettings }: Props = $props();

  type SharingStatus = {
    enabled: boolean;
    paired_clients: number;
  };
  type PairedConn = { label: string } | null;

  let sharing = $state<SharingStatus | null>(null);
  let paired = $state<PairedConn>(null);
  let lastPairedState: boolean | null = null;
  let pollHandle: ReturnType<typeof setInterval>;

  const effectiveOcrModel = $derived(
    remoteAi.effectiveOcrModel || settings.state.ocr_model || settings.state.ai_model,
  );
  const pairedAiTooltip = $derived(
    remoteAi.usesPairedServer
      ? `Served by paired office server${remoteAi.serverLabel ? ` (${remoteAi.serverLabel})` : ''}`
      : undefined,
  );

  const backupPill = $derived.by(() => {
    const s = backupStatusStore.status;
    if (!s || !isBackupConfigured(s)) return null;
    const h = classifyBackupHealth(s);
    return {
      severity: h.severity,
      label: h.code === 'protected' ? 'Backed up' : h.shortLabel,
      tooltip: h.summary,
      needsAttention: h.needsAttention,
    };
  });

  function openBackupSettings() {
    settingsNav.navigateTo('backup');
  }

  async function refresh() {
    try {
      sharing = await invoke<SharingStatus>('sharing_status');
    } catch { sharing = null; }
    try {
      paired = await invoke<PairedConn>('paired_endpoint');
    } catch { paired = null; }

    const isNowPaired = paired !== null;
    if (lastPairedState !== isNowPaired) {
      lastPairedState = isNowPaired;
      if (isNowPaired) {
        void remoteAi.refresh();
      } else {
        remoteAi.reset();
      }
    }
  }

  onMount(() => {
    refresh();
    // 5s poll matches ServerStatus.svelte's panel poll, so the statusbar
    // and the Sharing settings panel stay roughly in sync without coupling.
    pollHandle = setInterval(refresh, 5000);
  });

  onDestroy(() => {
    if (pollHandle) clearInterval(pollHandle);
  });
</script>

<div class="statusbar">
  <div class="status-left">
    {#if audio.state.state === 'recording'}
      <span class="status-indicator recording">● REC</span>
      <span class="status-timer">{formatDuration(audio.state.elapsed)}</span>
    {:else if audio.state.state === 'paused'}
      <span class="status-indicator paused">⏸ PAUSED</span>
      <span class="status-timer">{formatDuration(audio.state.elapsed)}</span>
    {:else if translation.phase === 'recording'}
      <span class="status-indicator recording" data-testid="statusbar-translation-status">● TRANSLATE</span>
      <span class="status-timer">{formatDuration(translation.elapsed)}</span>
    {:else if translation.phase === 'transcribing'}
      <span class="status-indicator translating" data-testid="statusbar-translation-status">Translate: Transcribing…</span>
    {:else if translation.phase === 'translating'}
      <span class="status-indicator translating" data-testid="statusbar-translation-status">Translate: Translating…</span>
    {:else if audio.state.state === 'stopped'}
      <span class="status-indicator stopped">■ Stopped</span>
    {:else}
      <span class="status-indicator ready">Ready</span>
    {/if}
  </div>

  <div class="status-right">
    {#if backupPill}
      <button
        type="button"
        class="backup-pill"
        class:good={backupPill.severity === 'good'}
        class:warn={backupPill.severity === 'warn' || backupPill.severity === 'info'}
        class:bad={backupPill.severity === 'bad'}
        title={backupPill.tooltip}
        onclick={openBackupSettings}
        data-testid="statusbar-backup-pill"
      >
        <span class="dot" aria-hidden="true"></span>
        {backupPill.label}
      </button>
      <span class="status-sep">·</span>
    {/if}
    <EndpointHealthPill {onopenSettings} />
    {#if sharing?.enabled}
      <span class="sharing-badge server" title="This machine is acting as an office server. Other paired clients can reach AI and transcription services via this device.">
        <span class="dot" aria-hidden="true"></span>
        Office Server
        {#if sharing.paired_clients > 0}
          <span class="badge-count">· {sharing.paired_clients} client{sharing.paired_clients === 1 ? '' : 's'}</span>
        {/if}
      </span>
      <span class="status-sep">·</span>
    {:else if paired}
      <span class="sharing-badge client" title={`Paired with office server${paired.label ? ` as “${paired.label}”` : ''}.`}>
        <span class="dot" aria-hidden="true"></span>
        Paired
      </span>
      <span class="status-sep">·</span>
    {/if}
    <span class="status-provider" title={pairedAiTooltip}>AI: {settings.state.ai_provider}/{settings.state.ai_model}</span>
    <span class="status-sep">·</span>
    <span class="status-provider">STT: {settings.state.stt_mode === 'remote' ? settings.state.stt_remote_model : settings.state.local_stt_engine === 'cohere' ? settings.state.cohere_model : settings.state.whisper_model}</span>
    <span class="status-sep">·</span>
    <span class="status-provider" title={pairedAiTooltip}>OCR: {effectiveOcrModel}</span>
  </div>
</div>

<style>
  .statusbar {
    height: var(--statusbar-height);
    background-color: var(--bg-secondary);
    border-top: 1px solid var(--border);
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 0 12px;
    font-size: 11px;
    color: var(--text-secondary);
    flex-shrink: 0;
  }

  .status-left {
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .status-right {
    display: flex;
    align-items: center;
    gap: 6px;
  }

  .status-indicator {
    font-weight: 500;
    letter-spacing: 0.02em;
  }

  .status-indicator.recording {
    color: var(--danger-text);
  }

  .status-indicator.translating {
    color: var(--accent-solid);
  }

  .backup-pill {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    padding: 1px 7px;
    border-radius: 999px;
    border: 1px solid transparent;
    background: transparent;
    color: var(--text-secondary);
    font-size: 11px;
    cursor: pointer;
    line-height: 1.4;
  }
  .backup-pill:hover {
    background: var(--bg-hover, rgba(128, 128, 128, 0.14));
  }
  .backup-pill .dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: currentColor;
  }
  .backup-pill.good {
    color: var(--text-secondary);
  }
  .backup-pill.good .dot {
    background: var(--success, #22c55e);
  }
  .backup-pill.warn {
    color: var(--warning-text, #f59e0b);
    border-color: color-mix(in srgb, var(--warning, #d97706) 40%, transparent);
    background: color-mix(in srgb, var(--warning, #d97706) 10%, transparent);
  }
  .backup-pill.bad {
    color: var(--danger-text, #ef4444);
    border-color: color-mix(in srgb, var(--danger, #dc2626) 45%, transparent);
    background: color-mix(in srgb, var(--danger, #dc2626) 12%, transparent);
  }

  .status-indicator.paused {
    color: var(--warning-text);
  }

  .status-indicator.stopped {
    color: var(--text-secondary);
  }

  .status-indicator.ready {
    color: var(--text-secondary);
  }

  .status-timer {
    font-family: var(--font-mono);
    font-size: 11px;
    color: var(--text-secondary);
  }

  .status-provider {
    font-size: 11px;
  }

  .status-sep {
    color: var(--border);
  }

  .sharing-badge {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    padding: 1px 7px;
    border-radius: 999px;
    font-weight: 600;
    letter-spacing: 0.02em;
    cursor: default;
  }
  .sharing-badge.server {
    background: var(--success-bg);
    color: var(--success-text);
    border: 1px solid color-mix(in srgb, var(--success) 35%, transparent);
  }
  .sharing-badge.client {
    background: color-mix(in srgb, var(--accent) 15%, transparent);
    color: var(--accent-solid);
    border: 1px solid color-mix(in srgb, var(--accent) 35%, transparent);
  }
  .sharing-badge .dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: currentColor;
    box-shadow: 0 0 4px currentColor;
  }
  .sharing-badge .badge-count {
    font-weight: 400;
    opacity: 0.8;
  }
</style>
