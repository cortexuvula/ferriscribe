<script lang="ts">
  import { cohereSupportsLanguage } from '../../../types';
  import { TRANSCRIPTION_LANGUAGES } from '../../../constants/languages';
  import { settings } from '../../../stores/settings.svelte';

  /** Whether the REMOTE engine that will transcribe is Cohere — an explicit
   *  choice (from the moment it is made), or the paired server's own. Local
   *  Cohere is derived here. */
  let { remoteCohere = false }: { remoteCohere?: boolean } = $props();

  const cohere = $derived(
    (settings.state.stt_mode === 'local' && settings.state.local_stt_engine === 'cohere') || remoteCohere,
  );

  /** Why a language change was refused — the picker is a guard, not just a
   *  disabled attribute. */
  let languageError = $state('');

  async function handleLanguageChange(e: Event) {
    const select = e.target as HTMLSelectElement;
    const value = select.value;
    languageError = '';
    if (cohere && !cohereSupportsLanguage(value)) {
      languageError = 'Choose a supported explicit transcription language before selecting Cohere. Auto-detect and Hindi are unavailable.';
      select.value = settings.state.language;
      return;
    }
    try {
      await settings.updateField('language', value);
    } catch {
      select.value = settings.state.language;
    }
  }

</script>

<div class="form-group">
  <label for="lang-select" class="form-label">Transcription Language</label>
  <select id="lang-select" value={settings.state.language} onchange={handleLanguageChange}>
    {#each TRANSCRIPTION_LANGUAGES as lang (lang.code)}
      <option value={lang.code} disabled={cohere && !cohereSupportsLanguage(lang.code)}>
        {lang.label}
      </option>
    {/each}
  </select>
  {#if languageError}
    <span class="field-error" role="alert">{languageError}</span>
  {/if}
  {#if cohere}
    <span class="form-hint" role={cohereSupportsLanguage(settings.state.language) ? undefined : 'alert'}>Cohere requires an explicit supported language. Auto-detect and Hindi are unavailable.{cohereSupportsLanguage(settings.state.language) ? '' : ' Select a supported language before transcribing.'}</span>
  {/if}
  <span class="form-hint">Controls the language hint passed to the transcription engine. Affects every recording.</span>
</div>

<style>
  .form-hint { color: var(--text-secondary); }
  .field-error { font-size: 11px; color: var(--danger-text); }
</style>
