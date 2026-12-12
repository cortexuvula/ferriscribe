<script lang="ts">
  import { invoke } from '@tauri-apps/api/core';
  import { open as openFileDialog } from '@tauri-apps/plugin-dialog';

  interface Props {
    reason: string;
  }
  const { reason }: Props = $props();

  let busy = $state(false);
  let errorMessage = $state<string | null>(null);
  let wipeConfirmText = $state('');
  let showWipeConfirm = $state(false);

  async function handleRestoreFromBackup() {
    if (busy) return;
    busy = true;
    errorMessage = null;
    try {
      const picked = await openFileDialog({
        multiple: false,
        filters: [{ name: 'SQLite database', extensions: ['db', 'sqlite', 'bak'] }],
      });
      if (!picked || Array.isArray(picked)) {
        busy = false;
        return;
      }
      await invoke('recover_database_from_path', { backupPath: picked });
      window.location.reload();
    } catch (e: unknown) {
      errorMessage = e instanceof Error ? e.message : String(e);
    } finally {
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
      window.location.reload();
    } catch (e: unknown) {
      errorMessage = e instanceof Error ? e.message : String(e);
    } finally {
      busy = false;
    }
  }

  function handleQuit() {
    // plugin-process is not currently bundled; closing the window is the
    // simplest portable shutdown signal for the recovery overlay.
    window.close();
  }
</script>

<div class="recovery-overlay">
  <div class="recovery-dialog" role="dialog" aria-modal="true" aria-labelledby="recovery-dialog-title">
    <h2 id="recovery-dialog-title">Encrypted database, missing access key</h2>
    <p>
      The database is encrypted, but the access key stored in your system
      keychain is missing or inaccessible. The data cannot be decrypted
      without it.
    </p>
    <p class="reason-line">Detail: {reason}</p>
    <p>
      This usually means the keychain was reset, the app was reinstalled,
      or the data folder was copied from another machine.
    </p>

    {#if errorMessage}
      <div class="error" role="alert">{errorMessage}</div>
    {/if}

    {#if showWipeConfirm}
      <div class="wipe-confirm">
        <p><strong>This will permanently delete your database.</strong></p>
        <p>Type <code>DELETE</code> to confirm:</p>
        <input bind:value={wipeConfirmText} disabled={busy} />
        <div class="actions">
          <button class="btn-cancel" onclick={() => (showWipeConfirm = false)} disabled={busy}>
            Cancel
          </button>
          <button class="btn-danger" onclick={handleWipeAndReset} disabled={busy || wipeConfirmText !== 'DELETE'}>
            Wipe and start fresh
          </button>
        </div>
      </div>
    {:else}
      <div class="actions">
        <button class="btn-primary" onclick={handleRestoreFromBackup} disabled={busy}>
          {busy ? 'Working…' : 'Restore from backup file'}
        </button>
        <button class="btn-danger" onclick={() => (showWipeConfirm = true)} disabled={busy}>
          Wipe and start fresh
        </button>
        <button class="btn-secondary" onclick={handleQuit} disabled={busy}>Quit</button>
      </div>
    {/if}
  </div>
</div>

<style>
  .recovery-overlay {
    position: fixed;
    inset: 0;
    background: var(--scrim, rgba(0, 0, 0, 0.55));
    display: flex;
    align-items: center;
    justify-content: center;
    z-index: 9999;
  }
  .recovery-dialog {
    background: var(--bg-card);
    color: var(--text-primary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    padding: 24px;
    max-width: 540px;
    width: 90%;
    max-height: 90vh;
    overflow-y: auto;
    box-shadow: var(--shadow-lg);
  }
  .reason-line {
    font-family: var(--font-mono, monospace);
    font-size: 0.85em;
    color: var(--text-secondary, #495057);
  }
  .error {
    background: var(--danger-bg);
    color: var(--danger-text);
    padding: 8px 12px;
    border-radius: 4px;
    margin-top: 12px;
  }
  .actions {
    display: flex;
    gap: 8px;
    flex-wrap: wrap;
    margin-top: 20px;
  }
  .btn-primary, .btn-danger, .btn-secondary, .btn-cancel {
    padding: 8px 16px;
    border-radius: 4px;
    border: 1px solid var(--border, #ccc);
    cursor: pointer;
    font-size: 14px;
    transition: background-color 0.15s ease, border-color 0.15s ease;
  }
  .btn-primary {
    background: var(--accent-solid);
    color: var(--text-inverse);
    border-color: var(--accent-solid);
  }
  .btn-primary:hover:not(:disabled) {
    background: var(--accent-solid-hover);
    border-color: var(--accent-solid-hover);
  }
  .btn-danger {
    background: var(--danger-solid);
    color: var(--text-inverse);
    border-color: var(--danger-solid);
  }
  .btn-danger:hover:not(:disabled) {
    background: var(--danger-solid-hover);
    border-color: var(--danger-solid-hover);
  }
  .btn-secondary, .btn-cancel {
    background: transparent;
    color: var(--text-primary);
  }
  .btn-secondary:hover:not(:disabled),
  .btn-cancel:hover:not(:disabled) {
    background: var(--bg-hover);
  }
  .wipe-confirm input {
    width: 100%;
    padding: 6px 10px;
    margin: 8px 0;
  }
</style>
