<script lang="ts">
  import { invoke } from '@tauri-apps/api/core';
  import { open as openFileDialog } from '@tauri-apps/plugin-dialog';
  import { formatError } from '../types/errors';
  import RestoreWizard from '../components/RestoreWizard.svelte';

  export type RecoveryKind = 'missing_key' | 'encryption_unavailable' | 'already_held';

  interface Props {
    reason: string;
    kind?: RecoveryKind;
  }
  const { reason, kind = 'missing_key' }: Props = $props();

  let busy = $state(false);
  let errorMessage = $state<string | null>(null);
  let wipeConfirmText = $state('');
  let showWipeConfirm = $state(false);
  let showRestoreWizard = $state(false);

  const heading = $derived.by(() => {
    switch (kind) {
      case 'already_held':
        return 'FerriScribe is already open or busy';
      case 'encryption_unavailable':
        return 'System keychain is locked or unavailable';
      default:
        return 'Encrypted database, missing access key';
    }
  });

  const explanation = $derived.by(() => {
    switch (kind) {
      case 'already_held':
        return 'Another FerriScribe window or a scheduled backup/maintenance task is currently using your data folder. Close the other window or wait a moment for the task to finish, then try again.';
      case 'encryption_unavailable':
        return 'Your patient database is encrypted, and FerriScribe could not access your system keychain to unlock it. Your data is still intact — unlock your keychain or allow FerriScribe access in system settings, then try again.';
      default:
        return 'Your database is encrypted, but its access key is missing from your system keychain. This usually happens if the keychain was reset, the app was moved to a new computer, or the data folder was copied manually.';
    }
  });

  async function handleRestart() {
    if (busy) return;
    busy = true;
    errorMessage = null;
    try {
      await invoke('restart_app_from_recovery');
    } catch (e: unknown) {
      errorMessage = formatError(e) || 'Could not restart FerriScribe. Please quit and reopen the app manually.';
      busy = false;
    }
  }

  async function handleQuit() {
    if (busy) return;
    busy = true;
    errorMessage = null;
    try {
      await invoke('quit_app_from_recovery');
    } catch (e: unknown) {
      errorMessage = formatError(e) || 'Could not quit automatically. Please close the window manually.';
      busy = false;
    }
  }

  async function handleRestoreLegacyPlaintext() {
    if (busy) return;
    busy = true;
    errorMessage = null;
    try {
      const picked = await openFileDialog({
        multiple: false,
        filters: [{ name: 'Unencrypted SQLite database', extensions: ['db', 'sqlite', 'bak'] }],
      });
      if (!picked || Array.isArray(picked)) {
        busy = false;
        return;
      }
      await invoke('recover_database_from_path', { backupPath: picked });
      await invoke('restart_app_from_recovery');
    } catch (e: unknown) {
      errorMessage = formatError(e) || 'Could not restore the selected database file.';
      busy = false;
    }
  }

  async function handleWipeAndReset() {
    if (busy) return;
    if (wipeConfirmText !== 'DELETE') return;
    busy = true;
    errorMessage = null;
    try {
      await invoke('recover_database_wipe');
      await invoke('restart_app_from_recovery');
    } catch (e: unknown) {
      errorMessage = formatError(e) || 'Could not reset the database.';
      busy = false;
    }
  }
</script>

{#if showRestoreWizard && kind !== 'already_held'}
  <RestoreWizard mode="recovery" onBackToDialog={() => (showRestoreWizard = false)} />
{:else}
<div class="recovery-overlay">
  <div class="recovery-dialog" role="dialog" aria-modal="true" aria-labelledby="recovery-dialog-title">
    <h2 id="recovery-dialog-title">{heading}</h2>
    <p>{explanation}</p>

    <details class="detail-box">
      <summary>Technical detail</summary>
      <p class="reason-line">{reason}</p>
    </details>

    {#if errorMessage}
      <div class="error" role="alert">{errorMessage}</div>
    {/if}

    {#if kind === 'already_held'}
      <div class="actions">
        <button class="btn-primary" onclick={() => void handleRestart()} disabled={busy}>
          {busy ? 'Restarting…' : 'Try again'}
        </button>
        <button class="btn-secondary" onclick={() => void handleQuit()} disabled={busy}>
          Quit
        </button>
      </div>
    {:else if showWipeConfirm}
      <div class="wipe-confirm">
        <p><strong>This will permanently remove the unreadable local database and start fresh.</strong></p>
        <p>Type <code>DELETE</code> to confirm:</p>
        <input bind:value={wipeConfirmText} disabled={busy} />
        <div class="actions">
          <button
            class="btn-cancel"
            onclick={() => {
              showWipeConfirm = false;
              wipeConfirmText = '';
            }}
            disabled={busy}
          >
            Cancel
          </button>
          <button
            class="btn-danger"
            onclick={() => void handleWipeAndReset()}
            disabled={busy || wipeConfirmText !== 'DELETE'}
          >
            {busy ? 'Resetting…' : 'Wipe and start fresh'}
          </button>
        </div>
      </div>
    {:else}
      <div class="actions">
        <button
          class="btn-primary"
          onclick={() => (showRestoreWizard = true)}
          disabled={busy}
          data-testid="recovery-restore-btn"
        >
          Restore from a FerriScribe backup
        </button>
        <button class="btn-secondary" onclick={() => void handleRestart()} disabled={busy}>
          {busy ? 'Restarting…' : 'Try again'}
        </button>
        <button class="btn-secondary" onclick={() => void handleQuit()} disabled={busy}>
          Quit
        </button>
      </div>

      <details class="advanced-box">
        <summary>Advanced recovery options</summary>
        <p class="hint">
          Use these options only if you do not have an encrypted FerriScribe backup or need to start
          with a blank database.
        </p>
        <div class="advanced-actions">
          {#if kind === 'missing_key'}
            <button
              class="btn-secondary"
              onclick={() => void handleRestoreLegacyPlaintext()}
              disabled={busy}
            >
              Advanced: import unencrypted SQLite file (.db)
            </button>
          {/if}
          <button
            class="btn-danger-subtle"
            onclick={() => (showWipeConfirm = true)}
            disabled={busy}
          >
            Wipe and start fresh…
          </button>
        </div>
      </details>
    {/if}
  </div>
</div>
{/if}

<style>
  .recovery-overlay {
    position: fixed;
    inset: 0;
    background: var(--scrim, rgba(0, 0, 0, 0.55));
    display: flex;
    align-items: center;
    justify-content: center;
    z-index: 9999;
    padding: 20px;
  }
  .recovery-dialog {
    background: var(--bg-card);
    color: var(--text-primary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    padding: 24px;
    max-width: 520px;
    width: 100%;
    box-shadow: var(--shadow-lg);
  }
  h2 {
    margin: 0 0 10px;
    font-size: 18px;
  }
  p {
    font-size: 13.5px;
    line-height: 1.5;
    color: var(--text-secondary);
    margin: 0 0 12px;
  }
  .detail-box,
  .advanced-box {
    margin: 12px 0;
    padding: 10px 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--bg-secondary);
    font-size: 12.5px;
  }
  summary {
    cursor: pointer;
    font-weight: 500;
    color: var(--text-primary);
  }
  .reason-line {
    font-family: var(--font-mono, monospace);
    font-size: 12px;
    margin: 8px 0 0;
    word-break: break-word;
  }
  .hint {
    margin: 8px 0 10px;
    font-size: 12.5px;
  }
  .error {
    background: color-mix(in srgb, var(--danger, #dc2626) 14%, transparent);
    border: 1px solid var(--danger, #dc2626);
    color: var(--danger-text, #ef4444);
    border-radius: var(--radius-sm);
    padding: 8px 10px;
    margin: 10px 0;
    font-size: 12.5px;
  }
  .actions,
  .advanced-actions {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    margin-top: 12px;
  }
  button {
    padding: 8px 14px;
    border-radius: var(--radius-sm);
    font-size: 13px;
    cursor: pointer;
    border: 1px solid var(--border);
  }
  .btn-primary {
    background: var(--accent);
    border-color: var(--accent);
    color: var(--bg-primary);
    font-weight: 500;
  }
  .btn-secondary,
  .btn-cancel {
    background: transparent;
    color: var(--text-primary);
  }
  .btn-danger {
    background: var(--danger, #dc2626);
    border-color: var(--danger, #dc2626);
    color: #fff;
  }
  .btn-danger-subtle {
    background: transparent;
    border-color: var(--danger, #dc2626);
    color: var(--danger-text, #ef4444);
  }
  button:disabled {
    opacity: 0.55;
    cursor: not-allowed;
  }
  .wipe-confirm input {
    width: 100%;
    padding: 7px 10px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--bg-primary);
    color: var(--text-primary);
    font-size: 13px;
  }
</style>
