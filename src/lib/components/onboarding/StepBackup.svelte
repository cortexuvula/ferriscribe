<script lang="ts">
  import BackupWizard from '../settings/BackupWizard.svelte';

  interface Props {
    onFinish: () => Promise<void>;
    onBack: () => void;
    finishing: boolean;
    finishError: string | null;
  }
  const { onFinish, onBack, finishing, finishError }: Props = $props();

  async function onBackupDone() {
    await onFinish();
  }

  async function skipBackup() {
    try {
      localStorage.setItem('ferriscribe-backup-nudge-dismissed', '1');
    } catch {
      // Ignore storage failures in restricted contexts.
    }
    await onFinish();
  }
</script>

<h2>One last thing: protect your data</h2>
<p class="hint">
  Set up a backup now — it takes about two minutes with a USB drive or a folder that syncs to
  the cloud. Everything stays encrypted, and no patient-identifying filenames ever leave this
  machine.
</p>

{#if finishError}
  <p class="error" role="alert">{finishError}</p>
{/if}

<div class="wizard-holder">
  <BackupWizard embedded doneDisabled={finishing} onDone={() => void onBackupDone()} />
</div>

<div class="actions">
  <button type="button" class="btn-secondary" onclick={onBack} disabled={finishing}>
    ← Back
  </button>
  <button type="button" class="btn-secondary" onclick={() => void skipBackup()} disabled={finishing}>
    {finishing ? 'Finishing…' : 'Skip for now'}
  </button>
</div>

<style>
  h2 {
    font-size: 18px;
    font-weight: 600;
    margin: 0 0 6px;
    color: var(--text-primary);
  }
  .hint {
    color: var(--text-secondary);
    font-size: 13px;
    line-height: 1.55;
    margin: 0 0 14px;
  }
  .wizard-holder {
    padding: 12px;
    background-color: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
  }
  .actions {
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: 10px;
    margin-top: 16px;
    flex-wrap: wrap;
  }
  .btn-secondary {
    padding: 8px 16px;
    background: transparent;
    color: var(--text-primary);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    cursor: pointer;
    font-size: 13px;
    font-weight: 500;
  }
  .btn-secondary:hover:not(:disabled) {
    border-color: var(--accent);
    background-color: var(--bg-hover);
  }
  .btn-secondary:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }
  .error {
    color: var(--danger-text);
    font-size: 12px;
    margin: 0 0 10px;
  }
</style>
