<script lang="ts">
  import { onMount } from 'svelte';
  import { invoke } from '@tauri-apps/api/core';

  interface EncryptionStatusResponse {
    state: string;
    key_present?: boolean;
    retained_plaintext_recovery_count?: number;
    has_retained_plaintext_recovery?: boolean;
  }

  let encryptionState = $state<'no-database' | 'plaintext' | 'encrypted' | 'unknown'>('unknown');
  let keyPresent = $state<boolean | null>(null);
  let retainedPlaintextCount = $state<number>(0);
  let confirmingRetire = $state<boolean>(false);
  let retiring = $state<boolean>(false);
  let retireMessage = $state<string | null>(null);
  let retireError = $state<string | null>(null);

  async function loadEncryptionStatus() {
    try {
      const result = await invoke<EncryptionStatusResponse>('database_encryption_status');
      encryptionState = (result.state as 'no-database' | 'plaintext' | 'encrypted') || 'unknown';
      keyPresent = typeof result.key_present === 'boolean' ? result.key_present : null;
      retainedPlaintextCount =
        typeof result.retained_plaintext_recovery_count === 'number'
          ? result.retained_plaintext_recovery_count
          : result.has_retained_plaintext_recovery
            ? 1
            : 0;
    } catch (e) {
      console.error('Failed to query database encryption status:', e);
      encryptionState = 'unknown';
      keyPresent = null;
      retainedPlaintextCount = 0;
    }
  }

  async function confirmRetirePlaintextCopies() {
    retiring = true;
    retireMessage = null;
    retireError = null;
    try {
      const res = await invoke<{ retired_count: number }>('retire_plaintext_recovery_copies');
      confirmingRetire = false;
      retireMessage = `Securely retired ${res.retired_count} plaintext recovery file(s).`;
      await loadEncryptionStatus();
    } catch (e) {
      retireError = typeof e === 'string' ? e : 'Could not retire plaintext recovery copies.';
    } finally {
      retiring = false;
    }
  }

  onMount(loadEncryptionStatus);
</script>

<h3 class="section-title" style="margin-top: 24px">Database Security</h3>
<p class="section-desc">
  Your medical records are stored in a SQLite database. The encryption
  key is stored in your operating system's keychain. Back up your
  database regularly — if the keychain entry is lost, the data cannot
  be recovered.
</p>
<div class="form-group">
  <span class="form-label">Encryption status</span>
  {#if encryptionState === 'encrypted' && keyPresent === false && retainedPlaintextCount > 0}
    <span class="status-pill plaintext">
      ⚠ Encrypted — key NOT found in OS keychain; {retainedPlaintextCount} retained plaintext recovery file{retainedPlaintextCount === 1 ? '' : 's'} still on disk
    </span>
  {:else if encryptionState === 'encrypted' && keyPresent === false}
    <span class="status-pill plaintext">
      ⚠ Encrypted — key NOT found in OS keychain (data may be unrecoverable)
    </span>
  {:else if encryptionState === 'encrypted' && retainedPlaintextCount > 0}
    <span class="status-pill plaintext">
      ⚠ Encrypted (key in OS keychain) — {retainedPlaintextCount} retained plaintext recovery file{retainedPlaintextCount === 1 ? '' : 's'} on disk
    </span>
  {:else if encryptionState === 'encrypted'}
    <span class="status-pill encrypted">✓ Encrypted (key in OS keychain)</span>
  {:else if encryptionState === 'plaintext'}
    <span class="status-pill plaintext">⚠ Plaintext (encryption disabled)</span>
  {:else if encryptionState === 'no-database'}
    <span class="status-pill">No database yet</span>
  {:else}
    <span class="status-pill">Checking…</span>
  {/if}
</div>

{#if retainedPlaintextCount > 0}
  <div class="retire-box">
    <p class="retire-desc">
      A prior encryption migration or database recovery preserved {retainedPlaintextCount} unencrypted
      recovery file{retainedPlaintextCount === 1 ? '' : 's'} under the local transition folder.
      These legacy copies remain readable on disk until securely retired.
    </p>
    {#if encryptionState === 'encrypted' && keyPresent === true}
      {#if !confirmingRetire}
        <button
          type="button"
          class="btn btn-warning"
          onclick={() => {
            confirmingRetire = true;
            retireError = null;
            retireMessage = null;
          }}
        >
          Retire plaintext recovery copies…
        </button>
      {:else}
        <div class="retire-confirm-row">
          <button
            type="button"
            class="btn btn-danger"
            disabled={retiring}
            onclick={confirmRetirePlaintextCopies}
          >
            {retiring ? 'Retiring…' : 'Confirm permanent deletion'}
          </button>
          <button
            type="button"
            class="btn btn-secondary"
            disabled={retiring}
            onclick={() => (confirmingRetire = false)}
          >
            Cancel
          </button>
        </div>
      {/if}
    {:else}
      <p class="retire-gated-note">
        Restore OS keychain access and verify the live encrypted database before retiring these
        plaintext recovery copies.
      </p>
    {/if}
  </div>
{/if}

{#if retireMessage}
  <p class="retire-feedback success">{retireMessage}</p>
{/if}
{#if retireError}
  <p class="retire-feedback error">{retireError}</p>
{/if}

<style>
  .section-desc {
    font-size: 12px;
    color: var(--text-secondary);
    margin-top: -8px;
  }

  .status-pill {
    display: inline-block;
    padding: 4px 10px;
    border-radius: 4px;
    font-size: 13px;
    background: var(--bg-tertiary);
    color: var(--text-secondary);
    border: 1px solid var(--border);
  }

  .status-pill.encrypted {
    background: var(--success-bg);
    color: var(--success-text);
    border-color: color-mix(in srgb, var(--success) 35%, transparent);
  }

  .status-pill.plaintext {
    background: var(--warning-bg);
    color: var(--warning-text);
    border-color: color-mix(in srgb, var(--warning) 35%, transparent);
  }

  .retire-box {
    margin-top: 10px;
    padding: 10px 12px;
    border-radius: 6px;
    border: 1px solid color-mix(in srgb, var(--warning) 40%, transparent);
    background: var(--warning-bg);
  }

  .retire-desc {
    margin: 0 0 8px 0;
    font-size: 12px;
    color: var(--warning-text);
  }

  .retire-gated-note {
    margin: 0;
    font-size: 12px;
    font-weight: 500;
    color: var(--warning-text);
  }

  .retire-confirm-row {
    display: flex;
    gap: 8px;
  }

  .retire-feedback {
    margin-top: 8px;
    font-size: 12px;
  }

  .retire-feedback.success {
    color: var(--success-text);
  }

  .retire-feedback.error {
    color: var(--danger, #c62828);
  }
</style>
