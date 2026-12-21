<script lang="ts">
  import { tick } from 'svelte';
  import { settings } from '../../stores/settings.svelte';
  import { updater } from '../../stores/updater.svelte';
  import { formatError } from '../../types/errors';

  interface Props {
    onNext: () => void;
    onBack: () => void;
    onSkip: () => void;
  }
  const { onNext, onBack, onSkip }: Props = $props();

  const UPDATE_OPTIONS: ReadonlyArray<{
    value: 'auto' | 'manual';
    icon: string;
    title: string;
    desc: string;
  }> = [
    {
      value: 'auto',
      icon: '🔄',
      title: 'Check automatically (recommended)',
      desc: 'Checks on launch and every 12 hours. Shows a discreet banner when an update is available.',
    },
    {
      value: 'manual',
      icon: '👐',
      title: "I'll check manually",
      desc: 'No automatic checks. You can check at any time via Settings → About & Updates → Check for updates now.',
    },
  ];

  let choice = $state<'auto' | 'manual'>(settings.state.auto_update_check ? 'auto' : 'manual');
  let saving = $state(false);
  let error = $state<string | null>(null);

  async function handleRadioKeydown(e: KeyboardEvent, index: number) {
    let nextIndex: number | null = null;
    if (e.key === 'ArrowDown' || e.key === 'ArrowRight') {
      nextIndex = (index + 1) % UPDATE_OPTIONS.length;
    } else if (e.key === 'ArrowUp' || e.key === 'ArrowLeft') {
      nextIndex = (index - 1 + UPDATE_OPTIONS.length) % UPDATE_OPTIONS.length;
    } else if (e.key === 'Home') {
      nextIndex = 0;
    } else if (e.key === 'End') {
      nextIndex = UPDATE_OPTIONS.length - 1;
    }
    if (nextIndex === null) return;
    e.preventDefault();
    const nextVal = UPDATE_OPTIONS[nextIndex].value;
    choice = nextVal;
    await tick();
    document.getElementById(`ob-update-${nextVal}`)?.focus();
  }

  async function saveAndNext() {
    if (saving) return;
    saving = true;
    error = null;
    const enabled = choice === 'auto';
    try {
      await settings.updateField('auto_update_check', enabled);
      if (enabled) {
        updater.startAutoCheck();
      } else {
        updater.stopAutoCheck();
      }
      onNext();
    } catch (e) {
      error = formatError(e);
    } finally {
      saving = false;
    }
  }

  async function skip() {
    if (saving) return;
    saving = true;
    error = null;
    try {
      // Skipping a privacy/network consent step must never silently opt the user
      // into outbound GitHub checks — default to disabled until explicitly opted in.
      await settings.updateField('auto_update_check', false);
      updater.stopAutoCheck();
      onSkip();
    } catch (e) {
      error = formatError(e);
    } finally {
      saving = false;
    }
  }
</script>

<h2 id="ob-updates-heading">Automatic updates</h2>
<p class="hint">
  FerriScribe can check for new versions automatically. The check contacts
  GitHub Releases for the latest version manifest — no patient data is ever sent.
</p>

<div class="mode-cards" role="radiogroup" aria-labelledby="ob-updates-heading">
  {#each UPDATE_OPTIONS as opt, idx (opt.value)}
    {@const selected = choice === opt.value}
    <button
      id={`ob-update-${opt.value}`}
      type="button"
      role="radio"
      aria-checked={selected}
      tabindex={selected ? 0 : -1}
      class="mode-card"
      class:selected
      disabled={saving}
      onclick={() => (choice = opt.value)}
      onkeydown={(e) => handleRadioKeydown(e, idx)}
    >
      <span class="mode-icon" aria-hidden="true">{opt.icon}</span>
      <div class="mode-info">
        <strong>{opt.title}</strong>
        <span>{opt.desc}</span>
      </div>
    </button>
  {/each}
</div>

{#if error}
  <p class="step-error" role="alert">Could not save update preference: {error}</p>
{/if}

<div class="actions">
  <button type="button" class="btn-back" onclick={onBack} disabled={saving}>← Back</button>
  <div class="actions-right">
    <button type="button" class="btn-skip" onclick={skip} disabled={saving}>Skip for now</button>
    <button type="button" class="btn-primary" onclick={saveAndNext} disabled={saving}>
      {saving ? 'Saving…' : 'Next →'}
    </button>
  </div>
</div>

<style>
  h2 { font-size: 18px; font-weight: 600; margin: 0 0 4px; color: var(--text-primary); }
  .hint { font-size: 13px; color: var(--text-secondary); margin: 0 0 16px; line-height: 1.5; }
  .mode-cards { display: flex; flex-direction: column; gap: 12px; }
  .mode-card {
    display: flex;
    align-items: flex-start;
    gap: 14px;
    text-align: left;
    padding: 16px;
    background-color: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    cursor: pointer;
    transition: border-color 0.15s ease, background-color 0.15s ease, box-shadow 0.15s ease;
  }
  .mode-card.selected {
    border-color: var(--accent);
    background-color: var(--accent-light);
    box-shadow: 0 0 0 1px var(--accent);
  }
  .mode-card:hover:not(:disabled) {
    border-color: var(--accent);
  }
  .mode-card:hover:not(:disabled):not(.selected) {
    background-color: var(--bg-hover);
  }
  .mode-icon { font-size: 26px; line-height: 1; flex-shrink: 0; }
  .mode-info { display: flex; flex-direction: column; gap: 3px; }
  .mode-info strong { font-size: 14px; color: var(--text-primary); }
  .mode-info span { font-size: 12px; color: var(--text-secondary); line-height: 1.4; }
  .step-error {
    margin: 12px 0 0;
    padding: 8px 10px;
    font-size: 12px;
    color: var(--danger-text);
    background-color: var(--danger-bg);
    border: 1px solid color-mix(in srgb, var(--danger) 40%, var(--border));
    border-radius: var(--radius-sm);
  }
  .actions {
    display: flex;
    flex-wrap: wrap;
    justify-content: space-between;
    align-items: center;
    gap: 10px;
    margin-top: 18px;
  }
  .actions-right {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 10px;
  }
  .btn-back {
    padding: 8px 14px;
    font-size: 13px;
    font-weight: 500;
    color: var(--text-primary);
    background-color: transparent;
    border: 1px solid var(--border-input);
    border-radius: var(--radius-sm);
    cursor: pointer;
  }
  .btn-back:hover:not(:disabled) {
    background-color: var(--bg-hover);
    border-color: var(--accent);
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
  .btn-skip:hover:not(:disabled) {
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
  .btn-primary:hover:not(:disabled) { background-color: var(--accent-solid-hover); }
</style>
