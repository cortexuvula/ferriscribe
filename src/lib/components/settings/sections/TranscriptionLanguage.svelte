<script lang="ts">
  import { cohereSupportsLanguage } from '../../../types';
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
    await settings.updateField('language', value);
  }

</script>

<div class="form-group">
  <label for="lang-select" class="form-label">Transcription Language</label>
  <select id="lang-select" value={settings.state.language} onchange={handleLanguageChange}>
    <option value="en-US">English</option>
    <option value="es-ES">Spanish (Español)</option>
    <option value="fr-FR">French (Français)</option>
    <option value="de-DE">German (Deutsch)</option>
    <option value="zh-CN">Chinese (中文)</option>
    <option value="pt-BR">Portuguese (Português)</option>
    <option value="ar-SA">Arabic (العربية)</option>
    <option value="ja-JP">Japanese (日本語)</option>
    <option value="el-GR">Greek (Ελληνικά)</option>
    <option value="it-IT">Italian (Italiano)</option>
    <option value="ko-KR">Korean (한국어)</option>
    <option value="nl-NL">Dutch (Nederlands)</option>
    <option value="pl-PL">Polish (Polski)</option>
    <option value="vi-VN">Vietnamese (Tiếng Việt)</option>
    <option value="hi-IN" disabled={cohere}>Hindi (हिन्दी)</option>
    <option value="" disabled={cohere}>Auto-detect (less reliable)</option>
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
