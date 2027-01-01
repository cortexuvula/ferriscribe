<script lang="ts">
  import { onMount, tick, untrack } from 'svelte';
  import {
    translation,
    decideLanguageChange,
    MAX_UTTERANCE_SECS,
  } from '../stores/translation.svelte';
  import { settings } from '../stores/settings.svelte';
  import { audio } from '../stores/audio.svelte';
  import { remoteStt } from '../stores/remoteStt.svelte';
  import { toasts } from '../stores/toasts.svelte';
  import { anyOverlayOpen } from '../stores/overlay';
  import { cohereSupportsLanguage } from '../types';
  import ConfirmDialog from '../components/ConfirmDialog.svelte';
  import { copyToClipboard } from '../utils/clipboard';
  import { formatMinsSecs, formatTimestamp } from '../utils/format';

  let messagesEl: HTMLDivElement | undefined = $state();
  let userNearBottom = $state(true);
  let typedInput = $state('');
  let typedSpeaker: 'provider' | 'patient' = $state('provider');
  let clearDialogOpen = $state(false);
  let langDialogOpen = $state(false);

  /** Local select values kept in sync with the store when committed; unconfirmed
   *  or invalid picks never corrupt the singleton store or active backend session. */
  let draftProviderLang = $state('');
  let draftPatientLang = $state('');
  let pendingLangChange: { provider: string; patient: string } | null = null;

  // Medical recording and translation capture share one microphone slot —
  // disable tap-to-talk while a recording runs or is transitioning elsewhere.
  const medicalRecordingActive = $derived(
    audio.state.state === 'recording' ||
      audio.state.state === 'paused' ||
      audio.busy
  );

  // Any async IPC or non-idle translation phase locks session controls.
  const controlsBusy = $derived(translation.busy || translation.phase !== 'idle');

  const patientTalkDisabled = $derived(
    translation.busy ||
      translation.pendingRetry ||
      medicalRecordingActive ||
      (translation.phase !== 'idle' &&
        !(translation.phase === 'recording' && translation.activeSpeaker === 'patient'))
  );

  const providerTalkDisabled = $derived(
    translation.busy ||
      translation.pendingRetry ||
      medicalRecordingActive ||
      (translation.phase !== 'idle' &&
        !(translation.phase === 'recording' && translation.activeSpeaker === 'provider'))
  );

  const canSwapLanguages = $derived(
    !controlsBusy &&
      Boolean(draftProviderLang) &&
      Boolean(draftPatientLang) &&
      draftProviderLang !== draftPatientLang
  );

  // Upfront Cohere STT language compatibility hint (Hindi / Russian are valid
  // translation languages but unsupported by Cohere speech transcription).
  const cohereActive = $derived(
    (settings.state.stt_mode === 'local' && settings.state.local_stt_engine === 'cohere') ||
      (settings.state.stt_mode === 'remote' &&
        (settings.state.stt_remote_engine === 'cohere' ||
          (settings.state.stt_remote_engine == null && remoteStt.effectiveEngine === 'cohere')))
  );

  const cohereUnsupportedLangs = $derived.by(() => {
    if (!cohereActive) return [] as string[];
    const unsupported: string[] = [];
    if (draftProviderLang && !cohereSupportsLanguage(draftProviderLang)) {
      unsupported.push(languageName(draftProviderLang));
    }
    if (draftPatientLang && !cohereSupportsLanguage(draftPatientLang)) {
      unsupported.push(languageName(draftPatientLang));
    }
    return unsupported;
  });

  // Keep draft select values synchronized with committed store values whenever
  // the confirmation dialog is not open.
  $effect(() => {
    const storeProvider = translation.providerLang;
    const storePatient = translation.patientLang;
    if (!untrack(() => langDialogOpen)) {
      draftProviderLang = storeProvider;
      draftPatientLang = storePatient;
    }
  });

  // Never keep typedSpeaker pointed at an unset patient language.
  $effect(() => {
    if (!draftPatientLang && typedSpeaker === 'patient') {
      typedSpeaker = 'provider';
    }
  });

  onMount(() => {
    // Seed the language pair from persisted settings BEFORE rehydration —
    // without this, the physician <select> renders its first option while
    // the store value stays '' (looks selected, isn't). A live backend
    // session (if any) then wins in rehydrate() inside init().
    if (!translation.providerLang) {
      translation.providerLang = settings.state.translation_provider_language || 'en';
    }
    if (!translation.patientLang) {
      translation.patientLang = settings.state.translation_patient_language || '';
    }
    draftProviderLang = translation.providerLang;
    draftPatientLang = translation.patientLang;
    void translation.init();

    window.addEventListener('keydown', handleGlobalKeydown);
    return () => {
      window.removeEventListener('keydown', handleGlobalKeydown);
    };
  });

  // The store is a singleton, so an in-flight utterance keeps completing
  // across tab switches — nothing to tear down on unmount (and because
  // unconfirmed language edits stay in local draft state, unmounting mid-
  // confirm never corrupts the singleton store).

  async function scrollToBottom() {
    await tick();
    if (messagesEl) {
      messagesEl.scrollTop = messagesEl.scrollHeight;
    }
  }

  function onScroll(e: Event) {
    const el = e.currentTarget as HTMLElement;
    userNearBottom = el.scrollHeight - el.scrollTop - el.clientHeight < 100;
  }

  // Only trigger auto-scroll on new entries or phase changes; read
  // `userNearBottom` untracked so gently scrolling back within 100px never
  // snaps the viewport to the bottom mid-scroll.
  $effect(() => {
    void translation.entries.length;
    void translation.phase;
    if (untrack(() => userNearBottom)) {
      void scrollToBottom();
    }
  });

  function speakerLabel(speaker: 'provider' | 'patient'): string {
    return speaker === 'provider' ? 'Physician' : 'Patient';
  }

  function languageName(code: string): string {
    const match = translation.languages.find((l) => l.code === code);
    return match ? match.name : code;
  }

  /** Handle a language-select change without corrupting the singleton store on
   *  invalid (equal) or unconfirmed picks. */
  function onLanguageChange(
    provider: string,
    patient: string,
    selectEl?: HTMLSelectElement,
    which?: 'provider' | 'patient'
  ) {
    const decision = decideLanguageChange(provider, patient, translation.entries.length);
    if (decision.action === 'none') {
      draftProviderLang = provider;
      draftPatientLang = patient;
      translation.providerLang = provider;
      translation.patientLang = patient;
      return;
    }
    if (decision.action === 'invalid') {
      translation.setNotice(decision.reason);
      // Immediately revert the select DOM + local draft to the committed store pair
      // so the UI never displays an invalid `en ⇄ en` pair over an active session.
      draftProviderLang = translation.providerLang;
      draftPatientLang = translation.patientLang;
      if (selectEl && which) {
        selectEl.value =
          which === 'provider' ? translation.providerLang : translation.patientLang;
      }
      return;
    }
    if (decision.action === 'confirm') {
      draftProviderLang = provider;
      draftPatientLang = patient;
      pendingLangChange = { provider, patient };
      langDialogOpen = true;
      return;
    }
    draftProviderLang = provider;
    draftPatientLang = patient;
    void applyLanguageChange(provider, patient);
  }

  async function applyLanguageChange(provider: string, patient: string) {
    const ok = await translation.restartSession(provider, patient);
    if (!ok) {
      draftProviderLang = translation.providerLang;
      draftPatientLang = translation.patientLang;
      return;
    }
    draftProviderLang = provider;
    draftPatientLang = patient;
    typedInput = '';
    try {
      await settings.save({
        ...settings.state,
        translation_provider_language: provider,
        translation_patient_language: patient,
      });
    } catch {
      // SettingsStore rolls back and records saveError; session itself succeeded.
    }
  }

  function swapLanguages() {
    if (!canSwapLanguages) return;
    onLanguageChange(draftPatientLang, draftProviderLang);
  }

  async function submitTyped() {
    const text = typedInput.trim();
    if (!text || controlsBusy) return;
    const ok = await translation.submitText(typedSpeaker, text);
    if (ok) {
      typedInput = '';
    }
  }

  function handleKeyDown(e: KeyboardEvent) {
    if (e.key === 'Enter' && !e.shiftKey) {
      e.preventDefault();
      void submitTyped();
    }
  }

  /** Guarded keyboard shortcuts for hands-on clinical turns:
   *  - Escape: cancel an active capture without running STT/LLM
   *  - Space: stop an active capture (when not focused in an interactive element)
   *  - Alt+1 / Alt+2: start/stop Patient or Physician capture */
  function handleGlobalKeydown(e: KeyboardEvent) {
    if (anyOverlayOpen()) return;

    if (
      e.key === 'Escape' &&
      ((translation.phase === 'recording' && !translation.busy) ||
        (translation.starting && !translation.cancelling))
    ) {
      e.preventDefault();
      void translation.cancelCapture();
      return;
    }

    const target = e.target as HTMLElement | null;
    const inInteractive =
      target !== null &&
      (target.tagName === 'INPUT' ||
        target.tagName === 'TEXTAREA' ||
        target.tagName === 'BUTTON' ||
        target.tagName === 'SELECT' ||
        target.tagName === 'SUMMARY' ||
        target.isContentEditable);

    if (e.altKey && !e.ctrlKey && !e.metaKey && !e.shiftKey) {
      if (e.code === 'Digit1' && !patientTalkDisabled) {
        e.preventDefault();
        void translation.capture('patient');
        return;
      }
      if (e.code === 'Digit2' && !providerTalkDisabled) {
        e.preventDefault();
        void translation.capture('provider');
        return;
      }
    }

    if (
      !inInteractive &&
      e.code === 'Space' &&
      translation.phase === 'recording' &&
      !translation.busy
    ) {
      e.preventDefault();
      void translation.capture(translation.activeSpeaker ?? 'provider');
    }
  }

  function requestClear() {
    if (translation.entries.length === 0 || controlsBusy) return;
    clearDialogOpen = true;
  }

  async function copyTranscript() {
    const text = await translation.exportText();
    if (!text) return;
    try {
      await copyToClipboard(text);
      toasts.success('Transcript copied to clipboard');
    } catch {
      toasts.error('Could not copy the transcript');
    }
  }

  // Sampled level meter — the store keeps the last 256 waveform peaks;
  // 24 evenly-spaced bars are enough for a live feel.
  const meterBars = $derived(
    translation.waveform.length > 0
      ? Array.from({ length: 24 }, (_, i) => {
          const idx = Math.floor((i / 24) * translation.waveform.length);
          return Math.min(1, Math.abs(translation.waveform[idx] ?? 0) * 4);
        })
      : Array.from({ length: 24 }, () => 0)
  );

  const phaseLabel = $derived(
    translation.phase === 'recording'
      ? `Listening — ${speakerLabel(translation.activeSpeaker ?? 'provider')} · tap again to stop`
      : translation.phase === 'transcribing'
        ? 'Transcribing…'
        : translation.phase === 'translating'
          ? 'Translating…'
          : ''
  );

  const nearCaptureCap = $derived(
    translation.phase === 'recording' && translation.elapsed >= MAX_UTTERANCE_SECS - 15
  );
</script>

<div class="translate-tab">
  <div class="translate-header">
    <div class="lang-pair">
      <label class="lang-select">
        <span class="lang-label">Physician</span>
        <select
          value={draftProviderLang}
          onchange={(e) =>
            onLanguageChange(
              e.currentTarget.value,
              draftPatientLang,
              e.currentTarget,
              'provider'
            )}
          disabled={controlsBusy}
        >
          {#if !draftProviderLang}
            <option value="" disabled hidden>Pick a language…</option>
          {/if}
          {#if draftProviderLang && !translation.languages.some((l) => l.code === draftProviderLang)}
            <option value={draftProviderLang}>{draftProviderLang}</option>
          {/if}
          {#each translation.languages as lang (lang.code)}
            <option value={lang.code}>{lang.name}</option>
          {/each}
        </select>
      </label>
      <button
        type="button"
        class="lang-swap-btn"
        onclick={swapLanguages}
        disabled={!canSwapLanguages}
        title="Swap physician and patient languages"
        aria-label="Swap physician and patient languages"
      >
        ⇄
      </button>
      <label class="lang-select">
        <span class="lang-label">Patient</span>
        <select
          value={draftPatientLang}
          onchange={(e) =>
            onLanguageChange(
              draftProviderLang,
              e.currentTarget.value,
              e.currentTarget,
              'patient'
            )}
          disabled={controlsBusy}
        >
          {#if !draftPatientLang}
            <option value="" disabled hidden>Pick a language…</option>
          {/if}
          {#if draftPatientLang && !translation.languages.some((l) => l.code === draftPatientLang)}
            <option value={draftPatientLang}>{draftPatientLang}</option>
          {/if}
          {#each translation.languages as lang (lang.code)}
            <option value={lang.code}>{lang.name}</option>
          {/each}
        </select>
      </label>
    </div>
    <div class="header-actions">
      <button
        type="button"
        class="header-btn"
        onclick={copyTranscript}
        disabled={translation.entries.length === 0}
        title="Copy the conversation transcript"
      >
        Copy transcript
      </button>
      <button
        type="button"
        class="header-btn"
        onclick={requestClear}
        disabled={translation.entries.length === 0 || controlsBusy}
        title="Clear the conversation"
      >
        Clear
      </button>
    </div>
  </div>

  {#if cohereUnsupportedLangs.length > 0}
    <div class="cohere-hint-banner" role="status">
      Cohere Transcribe cannot capture speech in {cohereUnsupportedLangs.join(' or ')}. You can
      still type utterances below, or switch the STT engine in Settings → Audio.
    </div>
  {/if}

  <div
    class="messages-area"
    bind:this={messagesEl}
    onscroll={onScroll}
    aria-live="polite"
    aria-relevant="additions text"
  >
    {#if translation.entries.length === 0 && translation.phase === 'idle'}
      <div class="welcome">
        <div class="welcome-icon" aria-hidden="true">🌐</div>
        <h2>Conversation Translation</h2>
        <p>
          Talk with a patient who speaks another language: tap who is
          speaking, and their words are transcribed and translated for the
          other person to read (or hear, with 🔊). Nothing is saved — the
          conversation lives only in this session.
        </p>
        {#if !draftPatientLang}
          <p class="welcome-hint">Pick the patient's language above to begin.</p>
        {/if}
      </div>
    {:else}
      {#each translation.entries as entry, i (i)}
        <div
          class="entry"
          class:provider={entry.speaker === 'provider'}
          class:patient={entry.speaker === 'patient'}
        >
          <div class="bubble">
            <div class="meta">
              <span class="role">{speakerLabel(entry.speaker)}</span>
              <span class="time">{formatTimestamp(entry.timestamp)}</span>
              <button
                type="button"
                class="meta-btn"
                onclick={() => void translation.speak(entry)}
                disabled={translation.captureActive || medicalRecordingActive || translation.speaking}
                title={translation.captureActive || medicalRecordingActive
                  ? 'Stop recording before playing audio'
                  : `Read the translation aloud (${languageName(entry.target_lang)})`}
                aria-label={`Read ${languageName(entry.target_lang)} translation aloud`}
              >
                🔊
              </button>
            </div>
            <div class="original" dir="auto" lang={entry.source_lang}>{entry.original}</div>
            <div class="translated" dir="auto" lang={entry.target_lang}>{entry.translated}</div>
          </div>
        </div>
      {/each}

      {#if translation.phase !== 'idle'}
        <div
          class="entry pending"
          class:provider={translation.activeSpeaker === 'provider'}
          class:patient={translation.activeSpeaker === 'patient'}
        >
          <div class="bubble">
            <div class="meta">
              <span class="role">
                {translation.activeSpeaker
                  ? speakerLabel(translation.activeSpeaker)
                  : 'Processing'}
              </span>
              {#if translation.phase === 'recording'}
                <span class="time" class:near-cap={nearCaptureCap}>
                  {formatMinsSecs(translation.elapsed)} / {formatMinsSecs(MAX_UTTERANCE_SECS)}
                </span>
              {/if}
            </div>
            <div class="phase-label">{phaseLabel}</div>
            {#if translation.phase === 'recording'}
              <div class="meter" aria-hidden="true">
                {#each meterBars as bar, i (i)}
                  <span class="bar" style="height:{Math.max(8, bar * 100)}%"></span>
                {/each}
              </div>
            {:else}
              <div class="dots" aria-hidden="true">
                <span class="dot"></span>
                <span class="dot"></span>
                <span class="dot"></span>
              </div>
            {/if}
          </div>
        </div>
      {/if}
    {/if}
  </div>

  {#if translation.error}
    <div class="error-banner" role="alert">
      {translation.error}
      <button
        type="button"
        class="error-dismiss"
        onclick={() => (translation.error = null)}
        aria-label="Dismiss error"
      >
        ✕
      </button>
    </div>
  {:else if translation.notice}
    <div class="notice-banner" role="status">
      {translation.notice}
      <button
        type="button"
        class="notice-dismiss"
        onclick={() => translation.dismissNotice()}
        aria-label="Dismiss notice"
      >
        ✕
      </button>
    </div>
  {/if}

  {#if translation.pendingRetry}
    <div class="pending-retry-banner" role="region" aria-label="Saved recording waiting for retry">
      <span class="pending-retry-text">
        {translation.pendingRetrySpeaker
          ? `${speakerLabel(translation.pendingRetrySpeaker)} recording saved — retry once ready or discard.`
          : 'Recording saved — retry once ready or discard.'}
      </span>
      <div class="pending-retry-actions">
        <button
          type="button"
          class="retry-btn"
          onclick={() => void translation.retryPendingUtterance()}
          disabled={controlsBusy}
        >
          Retry translation
        </button>
        <button
          type="button"
          class="discard-btn"
          onclick={() => void translation.discardPendingUtterance()}
          disabled={controlsBusy}
        >
          Discard recording
        </button>
      </div>
    </div>
  {/if}

  <div class="input-area">
    <div class="talk-row">
      <button
        type="button"
        class="talk-btn patient"
        class:active-capture={translation.phase === 'recording' && translation.activeSpeaker === 'patient'}
        aria-pressed={translation.phase === 'recording' && translation.activeSpeaker === 'patient'}
        onclick={() => void translation.capture('patient')}
        disabled={patientTalkDisabled}
        title={medicalRecordingActive
          ? 'A medical recording is in progress'
          : 'Tap to capture Patient speech (Alt+1)'}
      >
        {#if translation.phase === 'recording' && translation.activeSpeaker === 'patient'}
          ⏹ Stop
        {:else}
          🎤 Patient{draftPatientLang ? ` (${languageName(draftPatientLang)})` : ''}
        {/if}
      </button>
      <button
        type="button"
        class="talk-btn provider"
        class:active-capture={translation.phase === 'recording' && translation.activeSpeaker === 'provider'}
        aria-pressed={translation.phase === 'recording' && translation.activeSpeaker === 'provider'}
        onclick={() => void translation.capture('provider')}
        disabled={providerTalkDisabled}
        title={medicalRecordingActive
          ? 'A medical recording is in progress'
          : 'Tap to capture Physician speech (Alt+2)'}
      >
        {#if translation.phase === 'recording' && translation.activeSpeaker === 'provider'}
          ⏹ Stop
        {:else}
          🎤 Physician{draftProviderLang ? ` (${languageName(draftProviderLang)})` : ''}
        {/if}
      </button>
      {#if translation.phase === 'recording' || translation.starting || translation.cancelling}
        <button
          type="button"
          class="talk-btn cancel-capture"
          onclick={() => void translation.cancelCapture()}
          disabled={(translation.phase === 'recording' && translation.busy) || translation.cancelling}
          title="Discard this capture without transcribing (Esc)"
        >
          {translation.cancelling ? 'Cancelling…' : '✕ Cancel'}
        </button>
      {/if}
    </div>
    <div class="typed-row">
      <div class="speaker-toggle" role="group" aria-label="Typed text speaker">
        <button
          type="button"
          class:sel={typedSpeaker === 'provider'}
          aria-pressed={typedSpeaker === 'provider'}
          onclick={() => (typedSpeaker = 'provider')}
          disabled={controlsBusy}
        >
          {languageName(draftProviderLang || 'en')}
        </button>
        <button
          type="button"
          class:sel={typedSpeaker === 'patient'}
          aria-pressed={typedSpeaker === 'patient'}
          onclick={() => (typedSpeaker = 'patient')}
          disabled={controlsBusy || !draftPatientLang}
        >
          {languageName(draftPatientLang || '…')}
        </button>
      </div>
      <input
        type="text"
        dir="auto"
        class="typed-input"
        aria-label="Type what was said"
        placeholder="…or type what was said"
        bind:value={typedInput}
        onkeydown={handleKeyDown}
        disabled={controlsBusy}
      />
      <button
        type="button"
        class="send-btn"
        onclick={() => void submitTyped()}
        disabled={!typedInput.trim() || controlsBusy}
      >
        Translate
      </button>
    </div>
  </div>
</div>

<ConfirmDialog
  open={clearDialogOpen}
  title="Clear this conversation?"
  message="The translated conversation is only kept for this session — clearing it cannot be undone."
  confirmLabel="Clear"
  cancelLabel="Keep"
  danger
  onConfirm={() => {
    clearDialogOpen = false;
    typedInput = '';
    void translation.clear();
  }}
  onCancel={() => (clearDialogOpen = false)}
/>

<ConfirmDialog
  open={langDialogOpen}
  title="Change languages?"
  message="Changing the language pair starts a new conversation — the current translated history will be cleared."
  confirmLabel="Change languages"
  cancelLabel="Keep current"
  danger
  onConfirm={() => {
    langDialogOpen = false;
    if (pendingLangChange) {
      const next = pendingLangChange;
      pendingLangChange = null;
      typedInput = '';
      void applyLanguageChange(next.provider, next.patient);
    }
  }}
  onCancel={() => {
    langDialogOpen = false;
    pendingLangChange = null;
    // Snap the local selects back to the committed session's language pair.
    draftProviderLang = translation.providerLang;
    draftPatientLang = translation.patientLang;
  }}
/>

<style>
  .translate-tab {
    flex: 1;
    min-height: 0;
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }

  .translate-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 8px 16px;
    border-bottom: 1px solid var(--border);
    flex-wrap: wrap;
  }

  .lang-pair {
    display: flex;
    align-items: flex-end;
    gap: 8px;
    flex-wrap: wrap;
    min-width: 0;
  }

  .lang-select {
    display: flex;
    flex-direction: column;
    gap: 2px;
    min-width: 0;
  }

  .lang-label {
    font-size: 10px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--text-secondary);
  }

  .lang-select select {
    font-size: 13px;
    padding: 4px 28px 4px 8px;
    border-radius: var(--radius-sm);
    background-color: var(--bg-card);
    color: var(--text-primary);
    border: 1px solid var(--border);
    min-width: 130px;
    max-width: 100%;
  }

  .lang-swap-btn {
    font-size: 15px;
    padding: 3px 8px;
    line-height: 1.2;
    color: var(--text-secondary);
    background-color: var(--bg-card);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    cursor: pointer;
    flex-shrink: 0;
  }

  .lang-swap-btn:hover:not(:disabled) {
    background-color: var(--bg-hover);
    color: var(--text-primary);
    border-color: var(--accent);
  }

  .lang-swap-btn:disabled {
    opacity: 0.45;
    cursor: not-allowed;
  }

  .header-actions {
    display: flex;
    gap: 8px;
    flex-wrap: wrap;
  }

  .header-btn {
    font-size: 12px;
    padding: 4px 12px;
    color: var(--text-secondary);
    background-color: var(--bg-hover);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    cursor: pointer;
  }

  .header-btn:hover:not(:disabled) {
    background-color: var(--bg-primary);
  }

  .header-btn:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  .cohere-hint-banner {
    margin: 8px 12px 0;
    padding: 8px 12px;
    font-size: 12px;
    line-height: 1.45;
    color: var(--text-primary);
    background-color: var(--warning-bg);
    border: 1px solid color-mix(in srgb, var(--warning) 40%, transparent);
    border-radius: var(--radius-sm);
  }

  .messages-area {
    flex: 1;
    overflow-y: auto;
    padding: 12px 0;
  }

  .welcome {
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    height: 100%;
    text-align: center;
    padding: 40px;
    gap: 10px;
    color: var(--text-muted);
  }

  .welcome-icon {
    font-size: 48px;
    margin-bottom: 8px;
  }

  .welcome h2 {
    font-size: 20px;
    font-weight: 600;
    color: var(--text-secondary);
  }

  .welcome p {
    font-size: 13px;
    max-width: 400px;
    line-height: 1.6;
  }

  .welcome-hint {
    font-style: italic;
  }

  .entry {
    display: flex;
    margin: 6px 12px;
  }

  .entry.provider {
    justify-content: flex-start;
  }

  .entry.patient {
    justify-content: flex-end;
  }

  .bubble {
    max-width: 75%;
    border-radius: var(--radius-md);
    padding: 10px 12px;
    font-size: 13px;
    line-height: 1.6;
  }

  .provider .bubble {
    background-color: var(--bg-card);
    color: var(--text-primary);
    border: 1px solid var(--border);
    border-bottom-left-radius: 2px;
  }

  .patient .bubble {
    background-color: var(--accent-solid);
    color: var(--text-inverse);
    border-bottom-right-radius: 2px;
  }

  .meta {
    display: flex;
    gap: 8px;
    align-items: baseline;
    margin-bottom: 4px;
  }

  .role {
    font-size: 11px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
  }

  .time {
    font-size: 10px;
  }

  .time.near-cap {
    font-weight: 700;
    text-decoration: underline;
  }

  .provider .role,
  .provider .time,
  .provider .original {
    color: var(--text-secondary);
  }

  .meta-btn {
    margin-left: auto;
    padding: 0 4px;
    font-size: 12px;
    color: inherit;
    background: transparent;
    border: none;
    cursor: pointer;
    opacity: 0.9;
  }

  .meta-btn:hover:not(:disabled) {
    opacity: 1;
  }

  .meta-btn:disabled {
    opacity: 0.4;
    cursor: not-allowed;
  }

  .original {
    white-space: pre-wrap;
    word-break: break-word;
    font-size: 12px;
    font-style: italic;
    margin-bottom: 2px;
  }

  .translated {
    white-space: pre-wrap;
    word-break: break-word;
  }

  .meter {
    display: flex;
    align-items: center;
    gap: 2px;
    height: 32px;
    margin-top: 4px;
  }

  .bar {
    width: 4px;
    border-radius: 2px;
    background-color: currentColor;
    opacity: 0.7;
    transition: height 80ms linear;
  }

  .pending .phase-label {
    font-size: 12px;
    color: var(--text-secondary);
  }

  /* Patient-side pending bubble sits on the solid accent fill, where
   * --text-inverse maintains AA contrast in both themes. */
  .entry.pending.patient .phase-label {
    color: var(--text-inverse);
  }

  .dots {
    display: flex;
    gap: 4px;
    padding: 6px 0 2px;
  }

  .dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background-color: currentColor;
    opacity: 0.6;
    animation: pulse 1.2s ease-in-out infinite;
  }

  .dot:nth-child(2) { animation-delay: 0.2s; }
  .dot:nth-child(3) { animation-delay: 0.4s; }

  @keyframes pulse {
    0%, 80%, 100% { transform: scale(0.7); opacity: 0.4; }
    40% { transform: scale(1); opacity: 0.9; }
  }

  .notice-banner {
    display: flex;
    align-items: center;
    gap: 8px;
    margin: 0 12px 4px;
    padding: 8px 12px;
    font-size: 12px;
    color: var(--text-secondary);
    background-color: var(--bg-card);
    border: 1px solid var(--border);
    border-left: 3px solid var(--accent);
    border-radius: var(--radius-sm);
  }

  .notice-dismiss {
    margin-left: auto;
    background: transparent;
    border: none;
    color: inherit;
    cursor: pointer;
    font-size: 12px;
    padding: 0 4px;
  }

  .error-banner {
    display: flex;
    align-items: center;
    gap: 8px;
    margin: 0 12px 4px;
    padding: 8px 12px;
    font-size: 12px;
    line-height: 1.4;
    color: var(--danger-text);
    background-color: var(--danger-bg);
    border: 1px solid var(--danger);
    border-radius: var(--radius-sm);
  }

  .error-dismiss {
    margin-left: auto;
    flex-shrink: 0;
    background: transparent;
    border: none;
    color: inherit;
    cursor: pointer;
    font-size: 12px;
    padding: 0 4px;
  }

  .pending-retry-banner {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    flex-wrap: wrap;
    margin: 0 12px 6px;
    padding: 8px 12px;
    font-size: 12px;
    color: var(--text-primary);
    background-color: var(--bg-card);
    border: 1px solid var(--border);
    border-left: 3px solid var(--accent);
    border-radius: var(--radius-sm);
  }

  .pending-retry-text {
    line-height: 1.4;
  }

  .pending-retry-actions {
    display: flex;
    gap: 8px;
    flex-shrink: 0;
  }

  .retry-btn {
    padding: 5px 12px;
    font-size: 12px;
    font-weight: 500;
    color: var(--text-inverse);
    background-color: var(--accent-solid);
    border: none;
    border-radius: var(--radius-sm);
    cursor: pointer;
  }

  .retry-btn:hover:not(:disabled) {
    background-color: var(--accent-solid-hover);
  }

  .retry-btn:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  .discard-btn {
    padding: 5px 12px;
    font-size: 12px;
    font-weight: 500;
    color: var(--danger-text);
    background-color: transparent;
    border: 1px solid var(--danger);
    border-radius: var(--radius-sm);
    cursor: pointer;
  }

  .discard-btn:hover:not(:disabled) {
    background-color: var(--danger-bg);
  }

  .discard-btn:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  .input-area {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding: 12px;
    border-top: 1px solid var(--border);
    background-color: var(--bg-secondary);
    flex-shrink: 0;
  }

  .talk-row {
    display: flex;
    gap: 8px;
    flex-wrap: wrap;
  }

  .talk-btn {
    flex: 1 1 140px;
    padding: 12px 16px;
    font-size: 14px;
    font-weight: 500;
    border-radius: var(--radius-md);
    border: 1px solid var(--border);
    background-color: var(--bg-card);
    color: var(--text-primary);
    cursor: pointer;
    transition: background-color 0.15s ease, border-color 0.15s ease;
  }

  .talk-btn:hover:not(:disabled) {
    background-color: var(--bg-hover);
    border-color: var(--accent);
  }

  .talk-btn:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  .talk-btn.active-capture {
    background-color: var(--danger-solid);
    border-color: var(--danger-solid);
    color: var(--text-inverse);
  }

  .talk-btn.active-capture:hover:not(:disabled) {
    background-color: var(--danger-solid-hover);
    border-color: var(--danger-solid-hover);
  }

  .talk-btn.cancel-capture {
    flex: 0 1 auto;
    color: var(--danger-text);
    border-color: var(--danger);
    background-color: transparent;
  }

  .talk-btn.cancel-capture:hover:not(:disabled) {
    background-color: var(--danger-bg);
    border-color: var(--danger);
  }

  .typed-row {
    display: flex;
    gap: 8px;
    align-items: center;
    flex-wrap: wrap;
  }

  .speaker-toggle {
    display: flex;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    overflow: hidden;
    flex-shrink: 0;
  }

  .speaker-toggle button {
    padding: 6px 10px;
    font-size: 12px;
    background-color: var(--bg-card);
    color: var(--text-secondary);
    border: none;
    cursor: pointer;
    white-space: nowrap;
  }

  .speaker-toggle button:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  .speaker-toggle button.sel {
    background-color: var(--accent-solid);
    color: var(--text-inverse);
  }

  .typed-input {
    flex: 1 1 160px;
    min-width: 0;
    font-size: 13px;
    border-radius: var(--radius-md);
  }

  .send-btn {
    padding: 6px 14px;
    background-color: var(--accent-solid);
    color: var(--text-inverse);
    border: none;
    border-radius: var(--radius-md);
    font-size: 13px;
    font-weight: 500;
    cursor: pointer;
    white-space: nowrap;
  }

  .send-btn:hover:not(:disabled) {
    background-color: var(--accent-solid-hover);
  }

  .send-btn:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }
</style>
