<script lang="ts">
  import { countRecordings } from '../../api/recordings';
  import { recordings } from '../../stores/recordings.svelte';
  import { settingsNav } from '../../stores/settingsNav.svelte';
  import { snoozeBackupNudge } from '../../utils/backupNudge';

  interface Props {
    onFinish: () => Promise<boolean>;
    onBack: () => void;
    finishing: boolean;
    finishError: string | null;
    /** True when completing onboarding in paired Office Server client mode. */
    pairedClient?: boolean;
  }
  const { onFinish, onBack, finishing, finishError, pairedClient = false }: Props = $props();

  async function resolveAuthoritativeRecordingCount(): Promise<number> {
    try {
      const count = await countRecordings();
      if (typeof count === 'number' && Number.isFinite(count) && count >= 0) {
        return count;
      }
    } catch {
      // Fall back to loaded store list if backend count is unavailable.
    }
    return recordings.list.length;
  }

  async function setupAfterOnboarding() {
    const committed = await onFinish();
    if (!committed) return;
    settingsNav.navigateTo('backup');
  }

  async function remindMeLater() {
    const countPromise = resolveAuthoritativeRecordingCount();
    const committed = await onFinish();
    if (!committed) return;
    const currentCount = await countPromise;
    snoozeBackupNudge('onboarding', currentCount);
  }
</script>

<h2>One last thing: protect your clinical notes</h2>
<p class="hint">
  FerriScribe encrypts your notes and recordings locally. Backing up to a USB drive or synced folder
  keeps a safe copy off this computer — with zero patient-identifying filenames — so a lost or
  broken laptop never loses your charts.
</p>

{#if pairedClient}
  <div class="paired-note" role="note" data-testid="paired-backup-note">
    <strong>Note for paired Office Server clients:</strong> Pairing shares AI and transcription
    services with your Office Server — it does <em>not</em> automatically guarantee off-device
    backups for notes stored on this computer. Set up a backup here if you want local protection too.
  </div>
{/if}

<div class="choice-card">
  <p class="choice-lead">
    Setting up a backup takes about two minutes once you have a USB drive or folder ready.
  </p>
  <ul class="choice-bullets">
    <li>Everything is encrypted before it leaves this computer.</li>
    <li>You can change your backup drive, schedule, or recovery key anytime in Settings.</li>
  </ul>
</div>

{#if finishError}
  <p class="error" role="alert">{finishError}</p>
{/if}

<div class="actions">
  <button type="button" class="btn-secondary" onclick={onBack} disabled={finishing}>
    ← Back
  </button>
  <div class="right-actions">
    <button
      type="button"
      class="btn-secondary"
      onclick={() => void remindMeLater()}
      disabled={finishing}
    >
      {finishing ? 'Finishing…' : 'Remind me later'}
    </button>
    <button
      type="button"
      class="btn-primary"
      onclick={() => void setupAfterOnboarding()}
      disabled={finishing}
    >
      {finishing ? 'Finishing…' : 'Set up backup after onboarding'}
    </button>
  </div>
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
    margin: 0 0 12px;
  }
  .paired-note {
    padding: 10px 12px;
    margin-bottom: 12px;
    border-radius: var(--radius-sm);
    border: 1px solid var(--border);
    background: var(--bg-secondary);
    font-size: 12.5px;
    line-height: 1.5;
    color: var(--text-secondary);
  }
  .paired-note strong {
    color: var(--text-primary);
  }
  .choice-card {
    padding: 14px 16px;
    background-color: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
  }
  .choice-lead {
    margin: 0 0 8px;
    font-size: 13px;
    color: var(--text-primary);
    font-weight: 500;
  }
  .choice-bullets {
    margin: 0;
    padding-left: 18px;
    font-size: 12.5px;
    color: var(--text-secondary);
    line-height: 1.5;
  }
  .error {
    color: var(--danger-text);
    background-color: var(--danger-bg);
    border: 1px solid color-mix(in srgb, var(--danger) 40%, var(--border));
    border-radius: var(--radius-sm);
    padding: 8px 10px;
    font-size: 12px;
    margin: 10px 0 0;
  }
  .actions {
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: 10px;
    margin-top: 16px;
    flex-wrap: wrap;
  }
  .right-actions {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }
  .btn-primary {
    padding: 8px 18px;
    background-color: var(--accent-solid);
    color: var(--text-inverse);
    border: none;
    border-radius: var(--radius-sm);
    cursor: pointer;
    font-size: 13px;
    font-weight: 600;
    transition: background-color 0.15s ease;
  }
  .btn-primary:hover:not(:disabled) {
    background-color: var(--accent-solid-hover);
  }
  .btn-secondary {
    padding: 8px 16px;
    background-color: transparent;
    color: var(--text-primary);
    border: 1px solid var(--border-input);
    border-radius: var(--radius-sm);
    cursor: pointer;
    font-size: 13px;
    font-weight: 500;
  }
  .btn-secondary:hover:not(:disabled) {
    background-color: var(--bg-hover);
    border-color: var(--accent);
  }
  button:disabled {
    opacity: 0.55;
    cursor: not-allowed;
  }
</style>
