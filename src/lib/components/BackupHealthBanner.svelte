<script lang="ts">
  import { classifyBackupHealth, runBackupNow, type BackupJobResult } from '../api/backup';
  import { backupStatusStore } from '../stores/backupStatus.svelte';
  import { settingsNav } from '../stores/settingsNav.svelte';
  import { formatError } from '../types/errors';
  import { isBackupConfigured } from '../utils/backupNudge';

  interface RunNotice {
    severity: 'bad' | 'warn';
    label: string;
    text: string;
  }

  let runningNow = $state(false);
  let runNotice = $state<RunNotice | null>(null);

  const status = $derived(backupStatusStore.status);
  const health = $derived(status ? classifyBackupHealth(status) : null);

  const healthAttentionVisible = $derived.by(() => {
    if (!status || !health) return false;
    if (!isBackupConfigured(status)) return false;
    if (!health.needsAttention) return false;
    if (backupStatusStore.bannerDismissedCode === health.code) return false;
    return true;
  });

  const shouldShow = $derived(healthAttentionVisible || runNotice !== null);

  const bannerSeverity = $derived<'bad' | 'warn'>(
    runNotice?.severity === 'bad' || (healthAttentionVisible && health?.severity === 'bad')
      ? 'bad'
      : 'warn',
  );

  const canRunDirectly = $derived.by(() => {
    if (!status || !status.wrappingKeyPresent) return false;
    if (healthAttentionVisible && health) {
      return (
        health.code === 'drive-reconnected' ||
        health.code === 'stale' ||
        health.code === 'failed' ||
        health.code === 'never-ran'
      );
    }
    return runNotice !== null;
  });

  function noticeFromRunResult(result: BackupJobResult): RunNotice | null {
    if (result.statusWriteFailed) {
      return {
        severity: 'bad',
        label: 'Backup status not saved',
        text: 'The backup ran, but saving its status failed — open Backup Settings and refresh to confirm.',
      };
    }
    switch (result.outcome) {
      case 'verified':
        return null;
      case 'awaitingVerification':
        return {
          severity: 'warn',
          label: 'Upload queued',
          text: 'Waiting for independent verification on the backup server (not verified yet).',
        };
      case 'skipped':
        return {
          severity: 'warn',
          label: 'Backup skipped',
          text: 'Another backup was already running — try again shortly.',
        };
      default:
        return {
          severity: 'bad',
          label: 'Backup failed',
          text: 'The backup did not complete — open Backup Settings for details.',
        };
    }
  }

  async function handleRunNow() {
    if (runningNow) return;
    runningNow = true;
    runNotice = null;
    try {
      const result = await runBackupNow();
      runNotice = noticeFromRunResult(result);
    } catch (e) {
      runNotice = {
        severity: 'bad',
        label: 'Backup failed',
        text: formatError(e) || 'Backup could not be started.',
      };
    } finally {
      runningNow = false;
      await backupStatusStore.refresh();
    }
  }

  function openBackupSettings() {
    settingsNav.navigateTo('backup');
  }

  function dismissForSession() {
    runNotice = null;
    if (health && health.needsAttention) {
      backupStatusStore.dismissBannerFor(health.code);
    }
  }
</script>

{#if shouldShow}
  <div
    class="backup-health-banner"
    class:severity-bad={bannerSeverity === 'bad'}
    class:severity-warn={bannerSeverity === 'warn'}
    role="status"
    data-testid="backup-health-banner"
  >
    <span class="banner-text">
      {#if healthAttentionVisible && health}
        <strong>{health.shortLabel}:</strong>
        {health.summary}
        {#if runNotice}
          <span class:banner-err={runNotice.severity === 'bad'} data-testid="banner-run-notice">
            — {runNotice.text}
          </span>
        {/if}
      {:else if runNotice}
        <strong data-testid="banner-run-notice-label">{runNotice.label}:</strong>
        <span data-testid="banner-run-notice">{runNotice.text}</span>
      {/if}
    </span>
    <span class="banner-actions">
      {#if canRunDirectly}
        <button
          type="button"
          class="btn-action primary"
          onclick={() => void handleRunNow()}
          disabled={runningNow}
        >
          {runningNow ? 'Backing up…' : 'Back up now'}
        </button>
      {/if}
      <button type="button" class="btn-action" onclick={openBackupSettings}>
        Open Backup Settings
      </button>
      <button
        type="button"
        class="btn-dismiss"
        onclick={dismissForSession}
        aria-label="Dismiss backup notice for this session"
      >
        ✕
      </button>
    </span>
  </div>
{/if}

<style>
  .backup-health-banner {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 8px 14px;
    font-size: 12.5px;
    border-bottom: 1px solid var(--border);
    flex-shrink: 0;
  }
  .severity-warn {
    background: color-mix(in srgb, var(--warning, #d97706) 12%, var(--bg-secondary));
    color: var(--text-primary);
  }
  .severity-bad {
    background: color-mix(in srgb, var(--danger, #dc2626) 12%, var(--bg-secondary));
    color: var(--text-primary);
  }
  .banner-text {
    line-height: 1.4;
  }
  .banner-err {
    color: var(--danger-text, #ef4444);
  }
  .banner-actions {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-shrink: 0;
  }
  .btn-action {
    padding: 4px 10px;
    font-size: 12px;
    border-radius: var(--radius-sm);
    border: 1px solid var(--border);
    background: var(--bg-card);
    color: var(--text-primary);
    cursor: pointer;
  }
  .btn-action.primary {
    background: var(--accent);
    border-color: var(--accent);
    color: var(--bg-primary);
    font-weight: 500;
  }
  .btn-action:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }
  .btn-dismiss {
    background: transparent;
    border: none;
    color: var(--text-secondary);
    cursor: pointer;
    padding: 2px 6px;
    font-size: 13px;
  }
</style>
