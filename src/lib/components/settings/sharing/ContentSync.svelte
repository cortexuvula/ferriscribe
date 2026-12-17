<script lang="ts">
  import { onMount, onDestroy } from 'svelte';
  import { listen } from '@tauri-apps/api/event';
  import { settings } from '../../../stores/settings.svelte';
  import { recordings, startBackgroundSync, stopBackgroundSync } from '../../../stores/recordings.svelte';
  import { syncContentNow, subscribeContentSync } from '../../../api/contentSync';
  import { toasts } from '../../../stores/toasts.svelte';
  import { formatError } from '../../../types/errors';

  type Props = {
    visible: boolean;
    /** True when this machine is the office server. The server is the sync
     *  hub — clients push/pull to it — so "Sync Now" is meaningless here and
     *  would otherwise report "skipped" (it has no paired connection, by
     *  design). We show an explanatory hint instead of the button. */
    isServer?: boolean;
  };
  let { visible, isServer = false }: Props = $props();

  // Listen for sync-complete events so lastSyncedAt updates even when the
  // sync was triggered by startup or background timer (not the Sync Now
  // button in this component).
  let unlistenSyncComplete: (() => void) | null = null;

  // Race guard: the settings dialog can close before listen() resolves —
  // a resolved-after-unmount listener must unregister itself instead of
  // leaking (same disposed-flag discipline as the other listen sites).
  let disposed = false;

  onMount(async () => {
    try {
      const un = await listen('content-sync-complete', () => {
        recordings.lastSyncedAt = new Date();
      });
      if (disposed) {
        un();
      } else {
        unlistenSyncComplete = un;
      }
    } catch {
      // Non-fatal: event listener failure just means the timestamp won't update
    }
  });

  onDestroy(() => {
    disposed = true;
    unlistenSyncComplete?.();
  });

  async function onChange(e: Event) {
    const target = e.target as HTMLInputElement;
    const checked = target.checked;
    if (checked) {
      try {
        // Persist opt-in FIRST so backend `content_sync_target()` sees
        // `config.sync_content === true` before initial sync and SSE subscribe.
        await settings.updateField('sync_content', true);
        if (!isServer) {
          const summary = await syncContentNow();
          if (summary.disabled) {
            throw new Error(
              'Content sync is unavailable — verify Tailscale pairing and token.',
            );
          }
          await subscribeContentSync();
        }
        startBackgroundSync();
      } catch (err) {
        // Rollback: sync setup failed, revert the persisted toggle.
        target.checked = false;
        if (settings.state.sync_content) {
          await settings.updateField('sync_content', false).catch(() => {});
        }
        await subscribeContentSync().catch(() => {});
        stopBackgroundSync();
        console.error('Failed to enable content sync:', err);
        toasts.error('Could not enable content sync. Check your connection.');
      }
    } else {
      try {
        await settings.updateField('sync_content', false);
        await subscribeContentSync().catch(() => {});
        stopBackgroundSync();
      } catch (err) {
        target.checked = true;
        console.error('Failed to disable content sync:', err);
        toasts.error(`Could not disable content sync: ${formatError(err)}`);
      }
    }
  }

  // Start/stop background sync based on settings state (derived boolean so
  // unrelated settings edits don't reset the 5-minute timer).
  const syncEnabled = $derived(!!settings.state.sync_content);
  $effect(() => {
    if (syncEnabled) {
      startBackgroundSync();
    } else {
      stopBackgroundSync();
    }
  });

  async function handleSyncNow() {
    try {
      const summary = await recordings.syncNow();
      if (!summary) {
        // null = queued behind an in-flight sync OR the sync threw (the
        // store swallows errors; lastSyncError distinguishes the two).
        if (recordings.lastSyncError) {
          toasts.error(`Sync failed: ${recordings.lastSyncError}`);
        }
        return;
      }
      if (summary.disabled) {
        toasts.error(
          'Content sync skipped — check that sync is enabled, the pairing has a Tailscale address, and a token is present. See the logs for the specific reason.',
        );
      } else if (summary.pulled > 0 || summary.pushed > 0) {
        toasts.success(
          `Content sync complete — pulled ${summary.pulled}, pushed ${summary.pushed}` +
            (summary.merge_conflicts + summary.push_conflicts > 0
              ? `, ${summary.merge_conflicts + summary.push_conflicts} conflict(s)`
              : ''),
        );
      } else {
        toasts.success('Content sync complete (no changes)');
      }
    } catch (err) {
      toasts.error(`Sync failed: ${formatError(err)}`);
    }
  }

  function formatLastSynced(date: Date | null): string {
    if (!date) return 'never';
    const now = new Date();
    const diffMs = now.getTime() - date.getTime();
    const diffMin = Math.floor(diffMs / 60000);
    if (diffMin < 1) return 'just now';
    if (diffMin < 60) return `${diffMin}m ago`;
    const diffHr = Math.floor(diffMin / 60);
    return `${diffHr}h ago`;
  }
</script>

{#if visible}
  <div class="content-sync-section">
    <label class="form-row">
      <input
        type="checkbox"
        checked={settings.state.sync_content ?? false}
        onchange={onChange}
      />
      <span>
        Sync patient content via Tailscale
        <p class="hint">
          Syncs transcripts, SOAP notes, letters, peer discussions, and audio
          between this machine and the server over your encrypted Tailscale
          connection. Background sync runs every 5 minutes.
        </p>
        <p class="hint hint-warn">
          Requires Tailscale on both this machine and the server.
        </p>
      </span>
    </label>

    {#if settings.state.sync_content}
      <div class="sync-controls">
        {#if isServer}
          <span class="last-synced">
            This machine is the office server — client recordings sync here
            automatically as clients connect. There is nothing to sync out.
          </span>
        {:else}
          <button
            class="btn-sync-now"
            onclick={handleSyncNow}
            disabled={recordings.syncing}
          >
            {#if recordings.syncing}
              <span class="sync-spinner"></span>
              Syncing…
            {:else}
              Sync Now
            {/if}
          </button>
          <span class="last-synced">
            Last synced: {formatLastSynced(recordings.lastSyncedAt)}
          </span>
        {/if}
      </div>
    {/if}
  </div>
{/if}

<style>
  .content-sync-section { margin-top: 1rem; }
  .form-row { display: flex; gap: 10px; align-items: flex-start; }
  .hint { color: var(--text-secondary); font-size: 0.8rem; margin: 4px 0 0 0; }
  .hint-warn { color: var(--warning-text); }

  .sync-controls {
    display: flex;
    align-items: center;
    gap: 12px;
    margin-top: 8px;
    margin-left: 24px;
  }

  .btn-sync-now {
    padding: 6px 16px;
    font-size: 0.85rem;
    font-weight: 500;
    color: var(--text-primary);
    background-color: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    cursor: pointer;
    transition: background-color 0.15s ease, border-color 0.15s ease;
  }

  .btn-sync-now:hover:not(:disabled) {
    background-color: var(--bg-active);
    border-color: var(--accent);
  }

  .btn-sync-now:disabled {
    opacity: 0.6;
    cursor: wait;
  }

  .sync-spinner {
    display: inline-block;
    width: 12px;
    height: 12px;
    border: 2px solid var(--border);
    border-top-color: var(--accent);
    border-radius: 50%;
    animation: sync-spin 0.6s linear infinite;
    vertical-align: middle;
    margin-right: 6px;
  }

  @keyframes sync-spin {
    to { transform: rotate(360deg); }
  }

  .last-synced {
    font-size: 0.75rem;
    color: var(--text-secondary);
  }
</style>
