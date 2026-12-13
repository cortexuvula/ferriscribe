<script lang="ts">
  import { classifyBackupHealth, runBackupNow } from '../api/backup';
  import { backupStatusStore } from '../stores/backupStatus.svelte';
  import { settingsNav } from '../stores/settingsNav.svelte';
  import { formatError } from '../types/errors';
  import { isBackupConfigured } from '../utils/backupNudge';

  let runningNow = $state(false);
  let runError = $state<string | null>(null);

  const status = $derived(backupStatusStore.status);
  const health = $derived(status ? classifyBackupHealth(status) : null);

  const shouldShow = $derived.by(() => {
    if (!status || !health) return false;
    if (!isBackupConfigured(status)) return false;
    if (!health.needsAttention) return false;
    if (backupStatusStore.bannerDismissedCode === health.code) return false;
    return true;
  });

  const canRunDirectly = $derived.by(() => {
    if (!status || !health) return false;
    if (!status.wrappingKeyPresent) return false;
    return (
      health.code === 'drive-reconnected' ||
      health.code === 'stale' ||
      health.code === 'failed' ||
      health.code === 'never-ran'
    );
  });

  async function handleRunNow() {
    if (runningNow) return;
    runningNow = true;
    runError = null;
    try {
      await runBackupNow();
    } catch (e) {
      runError = formatError(e) || 'Backup could not be started.';
    } finally {
      runningNow = false;
      await backupStatusStore.refresh();
    }
  }

  function openBackupSettings() {
    settingsNav.navigateTo('backup');
  }

  function dismissForSession() {
    if (health) {
      backupStatusStore.dismissBannerFor(health.code);
    }
  }
</script>

{#if shouldShow && health}
  <div
    class="backup-health-banner"
    class:severity-bad={health.severity === 'bad'}
    class:severity-warn={health.severity === 'warn'}
    role="status"
    data-testid="backup-health-banner"
  >
    <span class="banner-text">
      <strong>{health.shortLabel}:</strong>
      {health.summary}
      {#if runError}
        <span class="banner-err"> — {runError}</span>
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
