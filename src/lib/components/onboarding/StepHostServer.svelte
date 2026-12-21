<script lang="ts">
  import ServerWizard from '../settings/sharing/ServerWizard.svelte';

  interface Props {
    onNext: () => void;
    onBack: () => void;
    onSkip: () => void;
  }
  const { onNext, onBack, onSkip }: Props = $props();

  let serverStarted = $state(false);
</script>

<h2>Set up this computer as your Office Server</h2>
<p class="hint">
  Start FerriScribe's authenticated clinic proxy on this machine so laptops and exam-room
  workstations can connect safely over your local network or Tailscale.
</p>

{#if serverStarted}
  <div class="callout success" role="status">
    ✓ Office Server is running. You can view pairing QR codes and manage connected devices anytime
    in <strong>Settings → Sharing</strong>.
  </div>
{:else}
  <div class="wizard-card">
    <ServerWizard ondone={() => (serverStarted = true)} />
  </div>
{/if}

<div class="actions">
  <button type="button" class="btn-secondary" onclick={onBack}>← Back</button>
  <div class="actions-right">
    {#if !serverStarted}
      <button type="button" class="btn-skip" onclick={onSkip}>Skip for now</button>
    {/if}
    <button type="button" class="btn-primary" onclick={onNext} disabled={!serverStarted}>
      Next →
    </button>
  </div>
</div>

<style>
  h2 {
    font-size: 18px;
    font-weight: 600;
    margin: 0 0 4px;
    color: var(--text-primary);
  }
  .hint {
    font-size: 13px;
    color: var(--text-secondary);
    margin: 0 0 14px;
    line-height: 1.5;
  }
  .wizard-card {
    padding: 14px;
    background-color: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
  }
  .callout.success {
    padding: 12px 14px;
    background-color: var(--success-bg);
    color: var(--success-text);
    border: 1px solid color-mix(in srgb, var(--success) 45%, var(--border));
    border-radius: var(--radius-md);
    font-size: 13px;
    line-height: 1.5;
  }
  .actions {
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: 10px;
    margin-top: 16px;
    flex-wrap: wrap;
  }
  .actions-right {
    display: flex;
    align-items: center;
    gap: 10px;
  }
  .btn-secondary {
    padding: 8px 16px;
    font-size: 13px;
    font-weight: 500;
    color: var(--text-primary);
    background-color: transparent;
    border: 1px solid var(--border-input);
    border-radius: var(--radius-sm);
    cursor: pointer;
  }
  .btn-secondary:hover {
    border-color: var(--accent);
    background-color: var(--bg-hover);
  }
  .btn-skip {
    padding: 6px 10px;
    font-size: 12px;
    color: var(--text-secondary);
    background: none;
    border: none;
    cursor: pointer;
    text-decoration: underline;
  }
  .btn-skip:hover {
    color: var(--text-primary);
  }
  .btn-primary {
    padding: 8px 20px;
    font-size: 13px;
    font-weight: 600;
    color: var(--text-inverse);
    background-color: var(--accent-solid);
    border: none;
    border-radius: var(--radius-sm);
    cursor: pointer;
  }
  .btn-primary:hover:not(:disabled) {
    background-color: var(--accent-solid-hover);
  }
  .btn-primary:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }
</style>
