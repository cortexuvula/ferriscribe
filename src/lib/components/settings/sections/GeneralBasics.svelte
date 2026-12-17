<script lang="ts">
  import { tick } from 'svelte';
  import { settings } from '../../../stores/settings.svelte';
  import { theme, type ThemePreference } from '../../../stores/theme.svelte';
  import { confirmDialog } from '../../../stores/confirm.svelte';
  import { playSoapCompleteChime } from '../../../utils/notificationSound';
  import { formatError } from '../../../types/errors';

  const THEME_OPTIONS: ReadonlyArray<{
    value: ThemePreference;
    label: string;
    desc: string;
  }> = [
    { value: 'system', label: 'System', desc: 'Follow OS' },
    { value: 'light', label: 'Light', desc: 'Daylight' },
    { value: 'dark', label: 'Dark', desc: 'Low light' },
  ];

  const currentTheme = $derived<ThemePreference>(settings.state.theme ?? 'system');

  async function selectTheme(next: ThemePreference) {
    if (next === currentTheme) return;
    theme.set(next);
    try {
      await settings.updateField('theme', next);
    } catch {
      // The store reports persistence failure; reflect the reloaded value.
      theme.set(settings.state.theme);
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
    document.getElementById(`theme-option-${nextPref}`)?.focus();
  }

  async function handleAutosaveChange(e: Event) {
    const checked = (e.target as HTMLInputElement).checked;
    try { await settings.updateField('autosave_enabled', checked); } catch { /* SettingsContent shows saveError. */ }
  }

  async function handleSoapSoundChange(e: Event) {
    const checked = (e.target as HTMLInputElement).checked;
    try {
      await settings.updateField('soap_notification_sound', checked);
    } catch { return; } // Do not preview a change that failed to save.
    if (checked) {
      // Preview the chime so the user knows exactly what they enabled.
      playSoapCompleteChime();
    }
  }

  /** Inline validation — an out-of-range interval is never persisted, so
   *  the field is reverted and told why instead of silently lying. */
  let autosaveError = $state('');

  async function handleAutosaveIntervalChange(e: Event) {
    const input = e.target as HTMLInputElement;
    const value = parseInt(input.value, 10);
    if (!isNaN(value) && value >= 10 && value <= 600) {
      autosaveError = '';
      try { await settings.updateField('autosave_interval_secs', value); } catch { /* SettingsContent shows saveError. */ }
    } else {
      autosaveError = 'Interval must be between 10 and 600 seconds.';
      input.value = String(settings.state.autosave_interval_secs);
    }
  }

  let rerunningSetup = $state(false);
  let rerunSetupError = $state('');

  async function handleRerunSetupWizard() {
    if (rerunningSetup) return;
    const confirmed = await confirmDialog({
      title: 'Run setup wizard again?',
      message:
        'This will reopen the first-run setup wizard so you can review your AI provider, microphone, language, and backup settings. Your existing recordings and settings will not be deleted.',
      confirmLabel: 'Run setup wizard',
    });
    if (!confirmed) return;
    rerunningSetup = true;
    rerunSetupError = '';
    try {
      await settings.updateField('onboarding_completed', false);
    } catch (e) {
      rerunSetupError = formatError(e);
    } finally {
      rerunningSetup = false;
    }
  }

</script>

<h3 class="section-title">General</h3>
<p class="section-desc">Make FerriScribe comfortable to work in.</p>
<h4 class="preference-heading">Appearance</h4>

<div class="form-group theme-form-group">
  <span id="theme-group-label" class="form-label">Theme</span>
  <div
    class="theme-radiogroup"
    role="radiogroup"
    aria-labelledby="theme-group-label"
  >
    {#each THEME_OPTIONS as opt, idx (opt.value)}
      {@const selected = currentTheme === opt.value}
      <button
        id={`theme-option-${opt.value}`}
        type="button"
        role="radio"
        class="theme-card"
        class:selected
        aria-checked={selected}
        tabindex={selected ? 0 : -1}
        onclick={() => selectTheme(opt.value)}
        onkeydown={(e) => handleThemeKeydown(e, idx)}
      >
        <span class={`theme-swatch swatch-${opt.value}`} aria-hidden="true">
          {#if opt.value === 'system'}
            <span class="swatch-half swatch-half-light">
              <span class="swatch-bar"></span>
              <span class="swatch-line"></span>
            </span>
            <span class="swatch-half swatch-half-dark">
              <span class="swatch-bar"></span>
              <span class="swatch-line"></span>
            </span>
          {:else}
            <span class="swatch-sidebar"></span>
            <span class="swatch-main">
              <span class="swatch-bar"></span>
              <span class="swatch-line"></span>
              <span class="swatch-line short"></span>
            </span>
          {/if}
        </span>
        <span class="theme-card-meta">
          <span class="theme-card-label">{opt.label}</span>
          <span class="theme-card-desc">{opt.desc}</span>
        </span>
      </button>
    {/each}
  </div>
  {#if currentTheme === 'system'}
    <span class="form-hint">
      Matches your OS appearance (currently {theme.resolved === 'dark' ? 'Dark' : 'Light'}).
    </span>
  {/if}
</div>

<h4 class="preference-heading">Saving</h4>
<div class="form-group">
  <label class="form-label checkbox-label">
    <input type="checkbox" checked={settings.state.autosave_enabled} onchange={handleAutosaveChange} />
    <span>Enable Autosave</span>
  </label>
</div>

<div class="form-group">
  <label for="autosave-interval" class="form-label">Autosave Interval (seconds)</label>
  <input
    id="autosave-interval"
    type="number"
    min="10"
    max="600"
    value={settings.state.autosave_interval_secs}
    onchange={handleAutosaveIntervalChange}
    disabled={!settings.state.autosave_enabled}
    aria-invalid={autosaveError ? 'true' : undefined}
  />
  {#if autosaveError}
    <span class="field-error" role="alert">{autosaveError}</span>
  {:else}
    <span class="form-hint">Between 10 and 600 seconds</span>
  {/if}
</div>

<h4 class="preference-heading">Notifications</h4>
<div class="form-group">
  <label class="form-label checkbox-label">
    <input
      type="checkbox"
      checked={settings.state.soap_notification_sound}
      onchange={handleSoapSoundChange}
    />
    <span>Play a sound when a SOAP note is generated</span>
  </label>
  <span class="form-hint">A short completion chime, played locally.</span>
</div>

<h4 class="preference-heading">Setup</h4>
<div class="form-group">
  <div class="setup-wizard-row">
    <button
      type="button"
      class="btn-rerun-setup"
      onclick={handleRerunSetupWizard}
      disabled={rerunningSetup}
    >
      {rerunningSetup ? 'Opening…' : 'Run setup wizard again'}
    </button>
  </div>
  {#if rerunSetupError}
    <span class="field-error" role="alert">Could not reopen setup wizard: {rerunSetupError}</span>
  {:else}
    <span class="form-hint">Walk through updates, language, specialty, microphone, AI provider, and backup settings again.</span>
  {/if}
</div>


<style>
  .theme-form-group > .form-label {
    grid-column: 1 / -1;
  }

  .theme-radiogroup {
    grid-column: 1 / -1;
    display: grid;
    grid-template-columns: repeat(3, minmax(0, 1fr));
    gap: 10px;
  }

  .theme-card {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding: 8px;
    border-radius: var(--radius-md);
    border: 1px solid var(--border);
    background-color: var(--bg-secondary);
    color: var(--text-primary);
    text-align: left;
    cursor: pointer;
    transition: border-color 0.15s ease, background-color 0.15s ease, box-shadow 0.15s ease;
  }

  .theme-card:hover {
    background-color: var(--bg-hover);
    border-color: var(--accent);
  }

  .theme-card.selected {
    border-color: var(--accent);
    background-color: var(--accent-light);
    box-shadow: 0 0 0 1px var(--accent);
  }

  .theme-swatch {
    display: flex;
    width: 100%;
    height: 44px;
    border-radius: var(--radius-sm);
    border: 1px solid var(--border);
    overflow: hidden;
  }

  .swatch-light {
    background-color: #ffffff;
  }
  .swatch-light .swatch-sidebar {
    width: 28%;
    background-color: #f1f3f5;
    border-right: 1px solid #dee2e6;
  }
  .swatch-light .swatch-main {
    flex: 1;
    display: flex;
    flex-direction: column;
    gap: 5px;
    padding: 7px 8px;
  }
  .swatch-light .swatch-bar {
    width: 45%;
    height: 6px;
    border-radius: 2px;
    background-color: #3b5bdb;
  }
  .swatch-light .swatch-line {
    width: 85%;
    height: 4px;
    border-radius: 2px;
    background-color: #ced4da;
  }
  .swatch-light .swatch-line.short {
    width: 60%;
  }

  .swatch-dark {
    background-color: #1a1b1e;
  }
  .swatch-dark .swatch-sidebar {
    width: 28%;
    background-color: #1e1f23;
    border-right: 1px solid #373a40;
  }
  .swatch-dark .swatch-main {
    flex: 1;
    display: flex;
    flex-direction: column;
    gap: 5px;
    padding: 7px 8px;
  }
  .swatch-dark .swatch-bar {
    width: 45%;
    height: 6px;
    border-radius: 2px;
    background-color: #748ffc;
  }
  .swatch-dark .swatch-line {
    width: 85%;
    height: 4px;
    border-radius: 2px;
    background-color: #373a40;
  }
  .swatch-dark .swatch-line.short {
    width: 60%;
  }

  .swatch-system {
    display: grid;
    grid-template-columns: 1fr 1fr;
  }
  .swatch-half {
    display: flex;
    flex-direction: column;
    gap: 5px;
    padding: 8px 6px;
  }
  .swatch-half-light {
    background-color: #ffffff;
    border-right: 1px solid #dee2e6;
  }
  .swatch-half-light .swatch-bar {
    width: 70%;
    height: 6px;
    border-radius: 2px;
    background-color: #3b5bdb;
  }
  .swatch-half-light .swatch-line {
    width: 90%;
    height: 4px;
    border-radius: 2px;
    background-color: #ced4da;
  }
  .swatch-half-dark {
    background-color: #1a1b1e;
  }
  .swatch-half-dark .swatch-bar {
    width: 70%;
    height: 6px;
    border-radius: 2px;
    background-color: #748ffc;
  }
  .swatch-half-dark .swatch-line {
    width: 90%;
    height: 4px;
    border-radius: 2px;
    background-color: #373a40;
  }

  .theme-card-meta {
    display: flex;
    flex-direction: column;
    gap: 1px;
  }

  .theme-card-label {
    font-size: 13px;
    font-weight: 600;
    color: var(--text-primary);
  }

  .theme-card-desc {
    font-size: 11px;
    color: var(--text-secondary);
  }

  .field-error {
    font-size: 12px;
    color: var(--danger-text);
  }

  .setup-wizard-row {
    display: flex;
    align-items: center;
  }

  .btn-rerun-setup {
    padding: 6px 14px;
    font-size: 13px;
    font-weight: 500;
    color: var(--text-primary);
    background-color: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    cursor: pointer;
    transition: background-color 0.15s ease, border-color 0.15s ease;
  }

  .btn-rerun-setup:hover:not(:disabled) {
    background-color: var(--bg-hover);
    border-color: var(--accent);
  }

  .btn-rerun-setup:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }

  @container (max-width: 420px) {
    .theme-radiogroup {
      grid-template-columns: minmax(0, 1fr);
    }
  }
</style>
