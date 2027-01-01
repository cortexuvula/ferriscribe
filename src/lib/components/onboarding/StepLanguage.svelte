<script lang="ts">
  import { onMount } from 'svelte';
  import { settings } from '../../stores/settings.svelte';
  import { cohereSupportsLanguage } from '../../types';
  import { TRANSCRIPTION_LANGUAGES, languageBaseCode } from '../../constants/languages';
  import { listSpecialtyPacks, type SpecialtyPackInfo } from '../../api/specialty';
  import { formatError } from '../../types/errors';

  interface Props {
    onNext: () => void;
    onBack: () => void;
    onSkip: () => void;
  }
  const { onNext, onBack, onSkip }: Props = $props();

  let selectedLanguage = $state(settings.state.language);
  let selectedSpecialty = $state<string>(
    settings.state.specialty === 'family-medicine' ? '' : (settings.state.specialty ?? ''),
  );
  let packs = $state<SpecialtyPackInfo[]>([]);
  let packsLoading = $state(true);
  let saving = $state(false);
  let error = $state<string | null>(null);

  const usablePacks = $derived.by(() => {
    const hasUserFamily = packs.some((p) => p.id === 'family-medicine' && p.source === 'user' && !p.error);
    return packs
      .filter((p) => !p.error)
      .filter((p) => !(p.id === 'family-medicine' && p.source === 'bundled' && !hasUserFamily))
      .sort((a, b) => a.name.localeCompare(b.name));
  });

  const activePackDescription = $derived.by(() => {
    if (!selectedSpecialty) {
      const fm = packs.find((p) => p.id === 'family-medicine' && !p.error);
      return fm?.description ?? 'Standard family-medicine clinical documentation prompts.';
    }
    return usablePacks.find((p) => p.id === selectedSpecialty)?.description ?? '';
  });

  const cohereIncompatible = $derived(!cohereSupportsLanguage(selectedLanguage));

  onMount(() => {
    let disposed = false;
    let loadSeq = 0;

    const refreshPacks = async () => {
      const seq = ++loadSeq;
      try {
        const list = await listSpecialtyPacks();
        if (disposed || seq !== loadSeq) return;
        packs = list;
        if (
          packsLoading &&
          selectedSpecialty === '' &&
          settings.state.specialty === 'family-medicine' &&
          list.some((p) => p.id === 'family-medicine' && p.source === 'user' && !p.error)
        ) {
          selectedSpecialty = 'family-medicine';
        }
      } catch {
        // Non-fatal: users can still finish with the built-in Family Medicine default.
      } finally {
        if (!disposed && seq === loadSeq) packsLoading = false;
      }
    };

    void refreshPacks();

    const handleFocus = () => {
      if (document.visibilityState !== 'hidden') {
        void refreshPacks();
      }
    };
    const handleVisibilityChange = () => {
      if (document.visibilityState === 'visible') {
        void refreshPacks();
      }
    };

    window.addEventListener('focus', handleFocus);
    document.addEventListener('visibilitychange', handleVisibilityChange);

    return () => {
      disposed = true;
      loadSeq++;
      window.removeEventListener('focus', handleFocus);
      document.removeEventListener('visibilitychange', handleVisibilityChange);
    };
  });

  async function saveAndNext() {
    if (saving) return;
    saving = true;
    error = null;
    try {
      const nextSpecialty = selectedSpecialty === '' ? null : selectedSpecialty;
      const prevBase = languageBaseCode(settings.state.language);
      const nextBase = languageBaseCode(selectedLanguage);
      const currentProviderLang = settings.state.translation_provider_language?.trim() ?? '';
      const shouldSyncTranslation =
        nextBase !== null &&
        (!currentProviderLang || currentProviderLang === prevBase);

      const nextConfig = {
        ...settings.state,
        language: selectedLanguage,
        specialty: nextSpecialty,
        ...(shouldSyncTranslation ? { translation_provider_language: nextBase } : {}),
      };
      await settings.save(nextConfig);
      onNext();
    } catch (e) {
      error = formatError(e);
    } finally {
      saving = false;
    }
  }
</script>

<h2>Language & specialty</h2>
<p class="hint">
  Pick the primary language spoken in your encounters and the clinical specialty
  pack used to tailor SOAP notes. You can change either anytime in Settings.
</p>

<div class="field">
  <label for="ob-language">Transcription language</label>
  <select id="ob-language" bind:value={selectedLanguage} disabled={saving}>
    {#each TRANSCRIPTION_LANGUAGES as lang (lang.code)}
      <option value={lang.code}>{lang.label}</option>
    {/each}
  </select>
  {#if cohereIncompatible}
    <span class="field-note">
      Supported by Whisper. If you choose Cohere Transcribe later, select one of its 14 explicit languages.
    </span>
  {/if}
</div>

<div class="field">
  <label for="ob-specialty">Clinical specialty pack</label>
  <select id="ob-specialty" bind:value={selectedSpecialty} disabled={saving || packsLoading}>
    <option value="">Family Medicine (Default)</option>
    {#each usablePacks as pack (pack.id)}
      <option value={pack.id}>
        {pack.icon ? `${pack.icon} ` : ''}{pack.name}
      </option>
    {/each}
  </select>
  {#if activePackDescription}
    <span class="field-note">{activePackDescription}</span>
  {/if}
</div>

{#if error}
  <p class="step-error" role="alert">Could not save language and specialty: {error}</p>
{/if}

<div class="actions">
  <button type="button" class="btn-back" onclick={onBack} disabled={saving}>← Back</button>
  <div class="actions-right">
    <button type="button" class="btn-skip" onclick={onSkip} disabled={saving}>Skip for now</button>
    <button type="button" class="btn-primary" onclick={saveAndNext} disabled={saving}>
      {saving ? 'Saving…' : 'Next →'}
    </button>
  </div>
</div>

<style>
  h2 { font-size: 18px; font-weight: 600; margin: 0 0 4px; color: var(--text-primary); }
  .hint { font-size: 13px; color: var(--text-secondary); margin: 0 0 16px; line-height: 1.5; }
  .field { display: flex; flex-direction: column; gap: 5px; margin-bottom: 14px; }
  label {
    font-size: 11px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--text-secondary);
  }
  select {
    height: 36px;
    padding: 0 28px 0 10px;
    font-size: 13px;
    color: var(--text-primary);
    background-color: var(--bg-input);
    border: 1px solid var(--border-input);
    border-radius: var(--radius-sm);
    cursor: pointer;
  }
  .field-note {
    font-size: 12px;
    color: var(--text-secondary);
    line-height: 1.4;
  }
  .step-error {
    margin: 4px 0 0;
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
