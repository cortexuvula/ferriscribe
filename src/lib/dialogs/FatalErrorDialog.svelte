<script lang="ts">
  import { invoke } from '@tauri-apps/api/core';
  import { formatError } from '../types/errors';
  import RestoreWizard from '../components/RestoreWizard.svelte';

  interface Props {
    message: string;
  }
  const { message }: Props = $props();

  let copied = $state(false);
  let busy = $state(false);
  let actionError = $state<string | null>(null);
  let showRestoreWizard = $state(false);

  async function handleCopy() {
    try {
      await navigator.clipboard.writeText(message);
      copied = true;
      setTimeout(() => (copied = false), 1500);
    } catch {
      // Clipboard may be unavailable in some webview contexts; the user can
      // still select the text manually from the <pre> block below.
    }
  }

  async function handleRestart() {
    if (busy) return;
    busy = true;
    actionError = null;
    try {
      await invoke('restart_app_from_recovery');
    } catch (e) {
      actionError = formatError(e) || 'Could not restart automatically. Please quit and reopen FerriScribe.';
      busy = false;
    }
  }

  async function handleQuit() {
    if (busy) return;
    busy = true;
    actionError = null;
    try {
      await invoke('quit_app_from_recovery');
    } catch (e) {
      actionError = formatError(e) || 'Could not quit automatically. Please close the window manually.';
      busy = false;
    }
  }
</script>

{#if showRestoreWizard}
  <RestoreWizard mode="recovery" onBackToDialog={() => (showRestoreWizard = false)} />
{:else}
<div class="fatal-overlay">
  <div class="fatal-dialog" role="dialog" aria-modal="true" aria-labelledby="fatal-dialog-title">
    <div class="fatal-icon" aria-hidden="true">⚠️</div>
    <h2 id="fatal-dialog-title">FerriScribe couldn't start</h2>
    <p>
      A critical error occurred during startup. This is usually caused by a
      corrupted database, a failed migration, or a file-system permissions
      problem.
    </p>
    <p>Your recordings are safe on disk — restarting may resolve transient issues.</p>

    <details>
      <summary>Technical detail</summary>
      <pre class="error-detail">{message}</pre>
      <button class="btn-copy" onclick={handleCopy}>
        {copied ? 'Copied' : 'Copy to clipboard'}
      </button>
    </details>

    <div class="hint">
      If this keeps happening, check your disk permissions or restore from a
      backup, then restart FerriScribe.
    </div>

    {#if actionError}
      <p class="action-error" role="alert">{actionError}</p>
    {/if}

    <div class="actions">
      <button
        class="btn-primary"
        onclick={() => (showRestoreWizard = true)}
        disabled={busy}
        data-testid="fatal-restore-btn"
      >
        Restore from a FerriScribe backup
      </button>
      <button class="btn-secondary" onclick={() => void handleRestart()} disabled={busy}>
        {busy ? 'Restarting…' : 'Restart'}
      </button>
      <button class="btn-secondary" onclick={() => void handleQuit()} disabled={busy}>Quit</button>
    </div>
  </div>
</div>
{/if}

<style>
  .fatal-overlay {
    position: fixed;
    inset: 0;
    background: var(--scrim, rgba(0, 0, 0, 0.6));
    display: flex;
    align-items: center;
    justify-content: center;
    z-index: 9999;
    padding: 24px;
  }

  .fatal-dialog {
    background: var(--bg-card);
    color: var(--text-primary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    padding: 28px;
    max-width: 560px;
    width: 100%;
    max-height: 90vh;
    overflow-y: auto;
    box-shadow: var(--shadow-lg);
    text-align: center;
  }

  .fatal-icon {
    font-size: 48px;
    margin-bottom: 12px;
  }

  h2 {
    font-size: 20px;
    font-weight: 600;
    margin: 0 0 12px;
  }

  p {
    font-size: 14px;
    line-height: 1.5;
    color: var(--text-secondary);
    margin: 8px 0;
  }

  details {
    text-align: left;
    margin: 16px 0;
    background: var(--danger-bg);
    border: 1px solid var(--border);
    border-radius: 6px;
    padding: 10px 14px;
  }

  summary {
    cursor: pointer;
    font-size: 13px;
    font-weight: 500;
    color: var(--danger-text);
  }

  .error-detail {
    font-family: var(--font-mono, monospace);
    font-size: 12px;
    line-height: 1.5;
    color: var(--text-primary);
    background: var(--bg-code);
    padding: 10px;
    border-radius: 4px;
    white-space: pre-wrap;
    word-break: break-word;
    margin: 10px 0 8px;
    max-height: 200px;
    overflow-y: auto;
  }

  .btn-copy {
    font-size: 12px;
    padding: 4px 10px;
    background: none;
    border: 1px solid var(--border);
    border-radius: 4px;
    color: var(--text-secondary);
    cursor: pointer;
  }

  .btn-copy:hover {
    color: var(--text-primary);
    border-color: var(--accent);
    background: var(--bg-hover);
  }

  .hint {
    font-size: 12px;
    color: var(--text-muted);
    margin-top: 16px;
    line-height: 1.5;
  }

  .actions {
    display: flex;
    gap: 8px;
    flex-wrap: wrap;
    justify-content: center;
    margin-top: 20px;
  }

  .btn-primary {
    padding: 10px 22px;
    border-radius: 6px;
    border: none;
    cursor: pointer;
    font-size: 14px;
    font-weight: 500;
    background-color: var(--accent-solid);
    color: var(--text-inverse);
    transition: background-color 0.15s ease;
  }

  .btn-primary:hover {
    background-color: var(--accent-solid-hover);
  }

  .btn-secondary {
    padding: 10px 18px;
    border-radius: 6px;
    border: 1px solid var(--border);
    cursor: pointer;
    font-size: 14px;
    font-weight: 500;
    background-color: transparent;
    color: var(--text-primary);
  }

  .btn-secondary:hover {
    background-color: var(--bg-hover);
  }
</style>
