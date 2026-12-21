<script lang="ts">
  /**
   * One-time Terms of Service acceptance gate.
   *
   * Rendered by App.svelte in place of the app shell whenever
   * `settings.committedState?.tos_accepted_at` is null (new users see it before
   * onboarding; existing users see it exactly once after the update that
   * introduces the field). Deliberately NOT closable — the Terms state
   * "if you do not accept, do not use the software", so the only exits are
   * Accept or quitting the application.
   */
  import { exit } from '@tauri-apps/plugin-process';
  import { settings } from '../stores/settings.svelte';
  import { TERMS_OF_SERVICE_TEXT } from '../terms';
  import { formatError } from '../types/errors';

  let accepting = $state(false);
  let quitting = $state(false);
  let error = $state<string | null>(null);

  async function accept() {
    if (accepting || quitting) return;
    accepting = true;
    error = null;
    try {
      await settings.updateField('tos_accepted_at', new Date().toISOString());
      // No navigation needed: the committed store update flips the App.svelte
      // gate reactively and this component unmounts.
    } catch (e) {
      error = formatError(e);
    } finally {
      accepting = false;
    }
  }

  async function quitApp() {
    if (accepting || quitting) return;
    quitting = true;
    try {
      await exit(0);
    } catch {
      window.close();
    } finally {
      quitting = false;
    }
  }
</script>

<div
  class="tos-gate"
  data-theme="dark"
  role="dialog"
  aria-modal="true"
  aria-labelledby="tos-gate-title"
>
  <div class="tos-panel">
    <h1 id="tos-gate-title">FerriScribe — Terms of Service</h1>
    <p class="tos-intro">
      Your use of FerriScribe means you accept these Terms. Please read them
      before continuing — they cover your obligations as the treating
      physician, patient consent, privacy, and the limits of the project's
      liability.
    </p>
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
    <div class="tos-scroll" tabindex="0" role="region" aria-label="Terms of Service text">
      <pre>{TERMS_OF_SERVICE_TEXT}</pre>
    </div>
    {#if error}
      <p class="tos-error" role="alert">Could not save your acceptance: {error} — try again.</p>
    {/if}
    <div class="tos-actions">
      <div class="tos-buttons">
        <button type="button" class="accept" onclick={accept} disabled={accepting || quitting}>
          {accepting ? 'Saving…' : 'I have read and accept the Terms of Service'}
        </button>
        <button type="button" class="quit" onclick={quitApp} disabled={accepting || quitting}>
          Quit FerriScribe
        </button>
      </div>
      <span class="decline-hint">
        If you do not accept, quit FerriScribe — the software cannot be used without acceptance.
      </span>
    </div>
  </div>
</div>

<style>
  .tos-gate {
    position: fixed;
    inset: 0;
    color-scheme: dark;
    color: var(--text-primary);
    background-color: var(--bg-primary);
    background-image: radial-gradient(
      ellipse at 50% 0%,
      color-mix(in srgb, var(--accent) 8%, var(--bg-primary)),
      var(--bg-primary) 70%
    );
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 24px;
    z-index: 1000;
  }
  .tos-panel {
    display: flex;
    flex-direction: column;
    max-width: 860px;
    width: 100%;
    height: 100%;
    max-height: 92vh;
    overflow-y: auto;
    background-color: var(--bg-card);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    box-shadow: var(--shadow-lg);
    padding: 24px 28px;
    gap: 14px;
  }
  .tos-panel h1 {
    margin: 0;
    font-size: 20px;
    font-weight: 700;
    color: var(--text-primary);
  }
  .tos-intro {
    margin: 0;
    font-size: 13px;
    color: var(--text-secondary);
    line-height: 1.5;
  }
  .tos-scroll {
    flex: 1;
    min-height: 140px;
    overflow-y: auto;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background-color: var(--bg-primary);
    padding: 16px;
  }
  .tos-scroll:focus-visible {
    outline: 2px solid var(--border-focus);
    outline-offset: 2px;
  }
  .tos-scroll pre {
    margin: 0;
    padding: 0;
    background: transparent;
    border-radius: 0;
    white-space: pre-wrap;
    word-break: break-word;
    font-family: var(--font-mono);
    font-size: 12px;
    line-height: 1.55;
    color: var(--text-primary);
  }
  .tos-error {
    margin: 0;
    padding: 8px 10px;
    font-size: 12px;
    color: var(--danger-text);
    background-color: var(--danger-bg);
    border: 1px solid color-mix(in srgb, var(--danger) 40%, var(--border));
    border-radius: var(--radius-sm);
  }
  .tos-actions {
    display: flex;
    flex-direction: column;
    gap: 8px;
    align-items: flex-start;
  }
  .tos-buttons {
    display: flex;
    flex-wrap: wrap;
    gap: 10px;
    align-items: center;
  }
  .accept {
    padding: 10px 18px;
    font-size: 13px;
    font-weight: 600;
    color: var(--text-inverse);
    background-color: var(--accent-solid);
    border: none;
    border-radius: var(--radius-sm);
    cursor: pointer;
  }
  .accept:hover:not(:disabled) { background-color: var(--accent-solid-hover); }
  .accept:disabled { opacity: 0.6; cursor: not-allowed; }
  .quit {
    padding: 10px 16px;
    font-size: 13px;
    font-weight: 500;
    color: var(--text-primary);
    background-color: transparent;
    border: 1px solid var(--border-input);
    border-radius: var(--radius-sm);
    cursor: pointer;
  }
  .quit:hover:not(:disabled) {
    background-color: var(--bg-hover);
    border-color: var(--accent);
  }
  .quit:disabled { opacity: 0.6; cursor: not-allowed; }
  .decline-hint {
    font-size: 11px;
    color: var(--text-secondary);
  }
</style>
