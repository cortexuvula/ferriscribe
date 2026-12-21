<script lang="ts">
  import { tick } from 'svelte';
  import { settings } from '../../stores/settings.svelte';
  import { theme, type ThemePreference } from '../../stores/theme.svelte';
  import { confirmDialog } from '../../stores/confirm.svelte';
  import { enterRestoreMode } from '../../api/restore';
  import { formatError } from '../../types/errors';

  interface Props {
    onContinue: () => void;
  }
  const { onContinue }: Props = $props();

  let restoreBusy = $state(false);
  let restoreError = $state<string | null>(null);

  async function handleRestoreFromBackup() {
    if (restoreBusy) return;
    restoreError = null;
    const ok = await confirmDialog({
      title: 'Restore from a backup?',
      message:
        'FerriScribe will restart into Restore Mode so you can safely restore your notes, recordings, and settings from a USB drive, folder, or Backup Server.',
      confirmLabel: 'Enter Restore Mode',
    });
    if (!ok) return;
    restoreBusy = true;
    try {
      await enterRestoreMode();
    } catch (e) {
      restoreError = formatError(e) || 'Could not enter Restore Mode.';
      restoreBusy = false;
    }
  }

  const THEME_OPTIONS: ReadonlyArray<{ value: ThemePreference; label: string }> = [
    { value: 'system', label: 'System' },
    { value: 'light', label: 'Light' },
    { value: 'dark', label: 'Dark' },
  ];

  const currentTheme = $derived<ThemePreference>(settings.state.theme ?? 'dark');

  async function selectTheme(next: ThemePreference) {
    if (next === currentTheme) return;
    theme.set(next);
    try {
      await settings.updateField('theme', next);
    } catch {
      theme.set(settings.state.theme ?? 'dark');
    }
  }

  async function handleThemeKeydown(e: KeyboardEvent, index: number) {
    let nextIndex: number | null = null;
    if (e.key === 'ArrowRight' || e.key === 'ArrowDown') {
      nextIndex = (index + 1) % THEME_OPTIONS.length;
    } else if (e.key === 'ArrowLeft' || e.key === 'ArrowUp') {
      nextIndex = (index - 1 + THEME_OPTIONS.length) % THEME_OPTIONS.length;
    } else if (e.key === 'Home') {
      nextIndex = 0;
    } else if (e.key === 'End') {
      nextIndex = THEME_OPTIONS.length - 1;
    }
    if (nextIndex === null) return;
    e.preventDefault();
    const nextPref = THEME_OPTIONS[nextIndex].value;
    void selectTheme(nextPref);
    await tick();
    document.getElementById(`ob-theme-${nextPref}`)?.focus();
  }
</script>

<div class="welcome">
  <div class="welcome-icon" aria-hidden="true">🎙️</div>
  <h1>Welcome to FerriScribe</h1>
  <p class="lead">
    A privacy-first medical scribe. Record a doctor–patient encounter, transcribe
    it locally or on your clinic's Office Server, and generate SOAP notes,
    referrals, and letters — without sending patient data to cloud AI.
  </p>
  <ul class="points">
    <li>
      <strong>Standalone or clinic Office Server.</strong> Keep everything on this
      computer, or pair over your private network / Tailscale with a clinic Office Server.
    </li>
    <li>
      <strong>No cloud AI.</strong> Works exclusively with local models via Ollama,
      LM Studio, or oMLX on your machine or clinic LAN.
    </li>
    <li>
      <strong>Clinical documents.</strong> SOAP notes, referrals, patient letters,
      and peer discussions in seconds.
    </li>
  </ul>

  <div class="theme-picker">
    <span id="ob-theme-label" class="theme-label">App appearance</span>
    <div class="theme-group" role="radiogroup" aria-labelledby="ob-theme-label">
      {#each THEME_OPTIONS as opt, idx (opt.value)}
        {@const selected = currentTheme === opt.value}
        <button
          id={`ob-theme-${opt.value}`}
          type="button"
          role="radio"
          class="theme-btn"
          class:selected
          aria-checked={selected}
          tabindex={selected ? 0 : -1}
          onclick={() => selectTheme(opt.value)}
          onkeydown={(e) => handleThemeKeydown(e, idx)}
        >
          {opt.label}
        </button>
      {/each}
    </div>
  </div>

  <button type="button" class="btn-primary" onclick={onContinue}>Let's get started →</button>

  <button
    type="button"
    class="restore-link"
    onclick={() => void handleRestoreFromBackup()}
    disabled={restoreBusy}
    data-testid="welcome-restore-btn"
  >
    {restoreBusy ? 'Restarting into Restore Mode…' : 'Moving from another computer? Restore from a backup'}
  </button>
  {#if restoreError}
    <p class="restore-error" role="alert">{restoreError}</p>
  {/if}
</div>

<style>
  .welcome {
    text-align: center;
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 14px;
  }
  .welcome-icon { font-size: 44px; line-height: 1; }
  h1 {
    font-size: 22px;
    font-weight: 700;
    margin: 0;
    color: var(--text-primary);
  }
  .lead {
    font-size: 14px;
    line-height: 1.6;
    color: var(--text-secondary);
    margin: 0;
    max-width: 460px;
  }
  .points {
    list-style: none;
    padding: 12px 16px;
    margin: 2px 0;
    text-align: left;
    display: flex;
    flex-direction: column;
    gap: 8px;
    width: 100%;
    max-width: 460px;
    background-color: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
  }
  .points li {
    font-size: 13px;
    color: var(--text-secondary);
    line-height: 1.5;
  }
  .points strong { color: var(--text-primary); }
  .theme-picker {
    display: flex;
    align-items: center;
    gap: 10px;
    flex-wrap: wrap;
    justify-content: center;
    margin-top: 2px;
  }
  .theme-label {
    font-size: 12px;
    font-weight: 600;
    color: var(--text-secondary);
  }
  .theme-group {
    display: inline-flex;
    padding: 3px;
    gap: 4px;
    background-color: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
  }
  .theme-btn {
    padding: 5px 12px;
    font-size: 12px;
    font-weight: 500;
    color: var(--text-secondary);
    background-color: transparent;
    border: 1px solid transparent;
    border-radius: var(--radius-sm);
    cursor: pointer;
    transition: background-color 0.15s ease, color 0.15s ease, border-color 0.15s ease;
  }
  .theme-btn:hover {
    color: var(--text-primary);
    background-color: var(--bg-hover);
  }
  .theme-btn.selected {
    color: var(--accent-hover);
    background-color: var(--accent-light);
    border-color: var(--accent);
    font-weight: 600;
  }
  .btn-primary {
    margin-top: 6px;
    padding: 10px 24px;
    background-color: var(--accent-solid);
    color: var(--text-inverse);
    border: none;
    border-radius: var(--radius-md);
    font-size: 14px;
    font-weight: 600;
    cursor: pointer;
    transition: background-color 0.15s ease;
  }
  .btn-primary:hover { background-color: var(--accent-solid-hover); }
  .restore-link {
    background: transparent;
    border: none;
    color: var(--accent);
    font-size: 12.5px;
    cursor: pointer;
    text-decoration: underline;
    padding: 4px 6px;
  }
  .restore-link:hover:not(:disabled) {
    color: var(--accent-hover);
  }
  .restore-link:disabled {
    opacity: 0.55;
    cursor: not-allowed;
  }
  .restore-error {
    color: var(--danger-text);
    background-color: var(--danger-bg);
    border: 1px solid color-mix(in srgb, var(--danger) 40%, var(--border));
    border-radius: var(--radius-sm);
    padding: 8px 10px;
    font-size: 12px;
    margin: 0;
  }
</style>
