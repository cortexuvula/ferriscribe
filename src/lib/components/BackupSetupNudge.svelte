<script lang="ts">
  import { onMount } from 'svelte';
  import { backupStatusStore } from '../stores/backupStatus.svelte';
  import { recordings } from '../stores/recordings.svelte';
  import { settingsNav } from '../stores/settingsNav.svelte';
  import {
    onBackupNudgeSnoozeChange,
    shouldShowSetupNudge,
    snoozeBackupNudge,
  } from '../utils/backupNudge';

  /** Session-only hide after clicking "Set up backup" (returns on next launch
   *  until backup is genuinely configured). */
  let hiddenForSession = $state(false);
  /** Bumped on snooze so the `$derived` re-reads localStorage immediately. */
  let snoozeVersion = $state(0);

  onMount(() => {
    if (recordings.activeTotal === null) {
      void recordings.refreshActiveTotal();
    }
    if (!backupStatusStore.status && !backupStatusStore.loading) {
      void backupStatusStore.refresh();
    }
    const unsubscribeSnooze = onBackupNudgeSnoozeChange(() => {
      snoozeVersion++;
    });
    return () => {
      unsubscribeSnooze();
    };
  });

  // Authoritative active recording count (never paginated `recordings.list.length`)
  // and reactive `backupStatusStore.status` so crossing the +3-recording snooze
  // threshold surfaces the reminder immediately without requiring a remount.
  const visible = $derived.by(() => {
    void snoozeVersion;
    if (hiddenForSession) return false;
    const status = backupStatusStore.status;
    const authoritativeCount = recordings.activeTotal;
    if (!status || authoritativeCount === null) return false;
    return shouldShowSetupNudge(status, authoritativeCount);
  });

  function dismissBackupNudge() {
    const count = recordings.activeTotal ?? recordings.list.length;
    snoozeBackupNudge('banner', count);
    snoozeVersion++;
  }

  function openBackupSettings() {
    hiddenForSession = true;
    settingsNav.navigateTo('backup');
  }
</script>

{#if visible}
  <div class="backup-nudge" role="status" data-testid="backup-setup-nudge">
    <span>
      Your recordings and notes currently exist only on this machine.
      Set up an encrypted backup to a drive or server to survive a disk failure.
    </span>
    <button class="nudge-action" onclick={openBackupSettings}>
      Set up backup
    </button>
    <button
      class="nudge-dismiss"
      onclick={dismissBackupNudge}
      title="Dismiss"
      aria-label="Dismiss backup reminder"
    >
      ✕
    </button>
  </div>
{/if}

<style>
  .backup-nudge {
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 10px 14px;
    margin-bottom: 10px;
    border: 1px solid var(--warning, #d97706);
    border-radius: var(--radius-md);
    background: var(--warning-bg);
    font-size: 13px;
    color: var(--text-primary);
  }
  .backup-nudge span {
    flex: 1;
  }
  .nudge-action {
    flex-shrink: 0;
    padding: 6px 14px;
    background: var(--accent-solid);
    color: var(--text-inverse);
    border: none;
    border-radius: var(--radius-sm);
    cursor: pointer;
    font-size: 12px;
    font-weight: 500;
  }
  .nudge-action:hover {
    background: var(--accent-solid-hover);
  }
  .nudge-dismiss {
    flex-shrink: 0;
    background: none;
    border: none;
    color: var(--text-secondary);
    cursor: pointer;
    font-size: 13px;
    padding: 2px 6px;
  }
</style>
