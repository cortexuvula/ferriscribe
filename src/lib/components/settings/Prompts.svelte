<script lang="ts">
  import { onDestroy, untrack } from 'svelte';
  import { settings } from '../../stores/settings.svelte';
  import { getDefaultPrompt, type DocType } from '../../api/prompts';
  import {
    getSpecialtyPackPrompt,
    listSpecialtyPacks,
    type SpecialtyPackInfo,
  } from '../../api/specialty';
  import {
    activePack,
    activeSource,
    conflictingDocTypes,
    packProvides,
    sourceLabel,
  } from '../../utils/specialtyPacks';
  import { toasts } from '../../stores/toasts.svelte';
  import { confirmDialog } from '../../stores/confirm.svelte';
  import { formatError } from '../../types/errors';
  import { sanitizedErr } from '../../utils/sanitizedErr';
  import type { IcdMode } from '../../icd';

  type PromptInfo = {
    key: DocType;
    label: string;
    configField: 'custom_soap_prompt' | 'custom_referral_prompt' | 'custom_letter_prompt' | 'custom_synopsis_prompt' | 'custom_peer_discussion_prompt';
    placeholders: { token: string; description: string }[];
  };

  const PROMPT_TYPES: PromptInfo[] = [
    {
      key: 'soap',
      label: 'SOAP Note',
      configField: 'custom_soap_prompt',
      placeholders: [
        { token: '{icd_label}', description: 'ICD code header line (from ICD version setting)' },
        { token: '{icd_instruction}', description: 'Inline ICD reference phrase' },
        { token: '{template_guidance}', description: 'SOAP template hint (FollowUp, NewPatient, etc.)' },
        { token: '{icd_candidates}', description: 'Candidate-code list for the selected ICD coding system (ICD-9 / ICD-10-CM / WHO ICD-11)' },
      ],
    },
    {
      key: 'referral',
      label: 'Referral Letter',
      configField: 'custom_referral_prompt',
      placeholders: [
        { token: '{recipient_type}', description: 'e.g. Cardiologist, Orthopaedics' },
        { token: '{urgency}', description: 'routine, urgent, emergency' },
      ],
    },
    {
      key: 'letter',
      label: 'Patient Letter',
      configField: 'custom_letter_prompt',
      placeholders: [
        { token: '{letter_type}', description: 'e.g. results, instructions, follow-up' },
      ],
    },
    {
      key: 'synopsis',
      label: 'Clinical Synopsis',
      configField: 'custom_synopsis_prompt',
      placeholders: [],
    },
    {
      key: 'peer_discussion',
      label: 'Peer Discussion',
      configField: 'custom_peer_discussion_prompt',
      placeholders: [
        { token: '{physician_name}', description: 'Name of the physician being discussed with' },
        { token: '{specialty}', description: 'Physician specialty' },
        { token: '{reason}', description: 'Reason for the discussion' },
      ],
    },
  ];

  let activePromptKey = $state<DocType>('soap');
  let promptEditorText = $state<string>('');
  let promptIsCustom = $state<boolean>(false);
  let promptDirty = $state<boolean>(false);
  let promptLoading = $state<boolean>(false);
  let promptSaveStatus = $state<'idle' | 'saving' | 'saved' | 'error'>('idle');
  // Handle for the "saved → idle" status timer; tracked so it can be cleared
  // on unmount and on rapid re-saves instead of firing on a stale closure.
  let promptStatusTimer: ReturnType<typeof setTimeout> | null = null;

  // ---- Specialty packs ----
  let packs = $state<SpecialtyPackInfo[]>([]);
  let packsLoadError = $state<string | null>(null);
  let packsLoaded = $state(false);
  let packsRefreshing = $state(false);
  let packsLoadGen = 0;
  let manualRefreshGen = 0;
  let destroyed = false;

  async function loadPacks(options: { refreshPrompt?: boolean; manual?: boolean } = {}) {
    const seq = ++packsLoadGen;
    if (options.manual) {
      manualRefreshGen = seq;
      packsRefreshing = true;
    }
    try {
      const next = await listSpecialtyPacks();
      if (destroyed || seq !== packsLoadGen) return;
      packs = next;
      packsLoadError = null;
      packsLoaded = true;
      if (options.refreshPrompt) {
        void refreshActivePackPrompt();
      }
    } catch (e) {
      if (destroyed || seq !== packsLoadGen) return;
      console.error('Failed to list specialty packs:', sanitizedErr(e));
      packsLoadError = formatError(e);
      packsLoaded = true;
    } finally {
      if (!destroyed && (seq === manualRefreshGen || seq === packsLoadGen)) {
        packsRefreshing = false;
      }
    }
  }

  function handleRefreshPacks() {
    void loadPacks({ refreshPrompt: true, manual: true });
  }

  /** The specialty value persisted in SQLite (`settings.committedState`),
   *  falling back to `settings.state` when `committedState` is unavailable
   *  (pre-load or mocked store). Fetching `getSpecialtyPackPrompt` keys on
   *  this rather than the optimistic `settings.state.specialty`, because
   *  `settings.updateField('specialty', ...)` mutates `state` synchronously
   *  before `save_settings` commits to SQLite. */
  const committedSpecialty = $derived(
    settings.committedState ? settings.committedState.specialty : settings.state?.specialty,
  );

  /** The pack serving the currently selected specialty (user packs already
   *  override bundled same-id packs on the backend). */
  const selectedPack = $derived(activePack(packs, settings.state?.specialty));

  /** The pack serving the backend-committed specialty — matches what
   *  `getSpecialtyPackPrompt` will resolve from SQLite. */
  const committedPack = $derived(activePack(packs, committedSpecialty));

  /** True when the stored specialty id no longer resolves to a usable pack
   *  (uninstalled or broken since it was saved). */
  const specialtyMissing = $derived.by(() => {
    if (!packsLoaded) return false;
    const id = settings.state?.specialty?.trim();
    if (!id) return false;
    return !packs.some((p) => p.id === id && !p.error);
  });

  /** Value bound to the specialty <select>. The bundled family-medicine
   *  pack is not listed separately — it IS the "Default" option — so an
   *  explicit family-medicine selection displays as Default (a user pack
   *  overriding that id still lists and selects normally). */
  const specialtySelectValue = $derived.by(() => {
    const id = settings.state?.specialty;
    if (!id) return '';
    if (
      id === 'family-medicine' &&
      !packs.some((p) => p.id === 'family-medicine' && p.source === 'user')
    ) {
      return '';
    }
    return id;
  });

  const specialtyConflicts = $derived(
    selectedPack
      ? conflictingDocTypes(
          {
            soap: settings.state?.custom_soap_prompt,
            referral: settings.state?.custom_referral_prompt,
            letter: settings.state?.custom_letter_prompt,
            synopsis: settings.state?.custom_synopsis_prompt,
            peer_discussion: settings.state?.custom_peer_discussion_prompt,
          },
          selectedPack,
        )
      : [],
  );

  async function handleSpecialtyChange(event: Event) {
    const value = (event.currentTarget as HTMLSelectElement).value;
    try {
      await settings.updateField('specialty', value === '' ? null : value);
    } catch (e) {
      console.error('Failed to save specialty:', sanitizedErr(e));
      toasts.error(`Could not save the specialty: ${formatError(e)}`);
      // A pack may have been deleted or broken on disk right before the user
      // selected it — re-scan immediately so the picker reflects disk state.
      void loadPacks({ refreshPrompt: true });
    }
  }

  const icdVersionValue = $derived<IcdMode>(settings.state?.icd_version ?? 'icd9');

  async function handleIcdVersionChange(event: Event) {
    const value = (event.currentTarget as HTMLSelectElement).value as IcdMode;
    try {
      await settings.updateField('icd_version', value);
    } catch (e) {
      console.error('Failed to save ICD coding system:', sanitizedErr(e));
      toasts.error(`Could not save the ICD coding system: ${formatError(e)}`);
    }
  }

  function packDocLabels(packInfo: SpecialtyPackInfo): string {
    const labels: Record<DocType, string> = {
      soap: 'SOAP',
      referral: 'Referral',
      letter: 'Letter',
      synopsis: 'Synopsis',
      peer_discussion: 'Peer Discussion',
    };
    return packInfo.provided_prompts.map((d) => labels[d]).join(', ');
  }

  onDestroy(() => {
    destroyed = true;
    packsLoadGen++;
    promptLoadGen++;
    if (promptStatusTimer) clearTimeout(promptStatusTimer);
  });

  // Monotonic generation counter: increments on every prompt switch so a
  // stale async load (or save/reset completion) can detect it no longer
  // belongs to the active prompt and skip its state writes.
  let promptLoadGen = 0;

  async function loadPromptEditor(docType: DocType) {
    const gen = ++promptLoadGen;
    promptLoading = true;
    promptDirty = false;
    promptSaveStatus = 'idle';
    try {
      const info = PROMPT_TYPES.find((p) => p.key === docType)!;
      // untrack: the reload effect must depend on activePromptKey and
      // editorReloadKey ONLY. settings.updateField replaces settings.state
      // wholesale, so a tracked read here re-ran the effect on EVERY
      // settings save — discarding in-progress prompt edits from any other
      // pane. committedPack likewise (its identity changes when the pack
      // list reloads).
      const customValue = untrack(
        () => settings.state?.[info.configField],
      ) as string | null | undefined;
      if (customValue && customValue.length > 0) {
        if (destroyed || gen !== promptLoadGen) return; // user switched while loading
        promptEditorText = customValue;
        promptIsCustom = true;
        return;
      }
      promptIsCustom = false;
      // The committed pack serves this doc type → show the assembled pack
      // prompt (body + safety block), exactly what generation sends before
      // placeholder substitution — not the built-in default.
      if (untrack(() => packProvides(committedPack, docType))) {
        const assembled = await getSpecialtyPackPrompt(docType);
        if (destroyed || gen !== promptLoadGen) return; // stale load — user moved on
        if (assembled != null) {
          promptEditorText = assembled;
          return;
        }
        // The pack vanished between listing and fetching (uninstalled or
        // broke mid-session) → fall through to the built-in default.
      }
      const defaultText = await getDefaultPrompt(docType);
      if (destroyed || gen !== promptLoadGen) return; // stale load — user moved on
      promptEditorText = defaultText;
    } catch (e) {
      if (destroyed || gen !== promptLoadGen) return;
      console.error('Failed to load prompt editor:', sanitizedErr(e));
      promptEditorText = '';
      promptIsCustom = false;
      // A pack can list fine yet fail to resolve for display (e.g. a user
      // pack over the 50K prompt cap but under the 1 MiB list cap) — a
      // silently blank editor would look like data loss.
      toasts.error(`Could not load the prompt: ${formatError(e)}`);
    } finally {
      if (!destroyed && gen === promptLoadGen) promptLoading = false;
    }
  }

  /** Re-fetch the active pack's prompt body from disk after a pack refresh
   *  when the pack identity/source didn't change (e.g. the user edited a
   *  custom pack's `soap_prompt.md` on disk without touching `manifest.json`).
   *  Runs in place without flashing "Loading…" and never clobbers unsaved
   *  drafts or active custom prompt overrides. */
  async function refreshActivePackPrompt() {
    if (destroyed || untrack(() => promptDirty)) return;
    const doc = untrack(() => activePromptKey);
    const info = PROMPT_TYPES.find((p) => p.key === doc)!;
    const customValue = untrack(
      () => settings.state?.[info.configField],
    ) as string | null | undefined;
    if (customValue && customValue.length > 0) return;

    // If editorReloadKey already changed (pack added/removed/broken/source
    // flipped), the reactive $effect below will run loadPromptEditor(doc).
    if (untrack(() => editorReloadKey) !== loadedSourceKey) return;

    const pack = untrack(() => committedPack);
    if (!packProvides(pack, doc)) return;

    const gen = ++promptLoadGen;
    try {
      const assembled = await getSpecialtyPackPrompt(doc);
      if (destroyed || gen !== promptLoadGen || untrack(() => promptDirty)) return;
      if (assembled != null) {
        promptEditorText = assembled;
        promptIsCustom = false;
        return;
      }
      const defaultText = await getDefaultPrompt(doc);
      if (destroyed || gen !== promptLoadGen || untrack(() => promptDirty)) return;
      promptEditorText = defaultText;
      promptIsCustom = false;
    } catch (e) {
      if (destroyed || gen !== promptLoadGen || untrack(() => promptDirty)) return;
      console.error('Failed to refresh prompt editor:', sanitizedErr(e));
      promptEditorText = '';
      promptIsCustom = false;
      toasts.error(`Could not load the prompt: ${formatError(e)}`);
    } finally {
      if (!destroyed && gen === promptLoadGen) promptLoading = false;
    }
  }

  /**
   * Guard for leaving the editor with unsaved changes — shared by the
   * prompt-type switcher here and by the settings-dialog close path
   * (SettingsContent.confirmDiscardEdits → SettingsDialog). Resolves true
   * when it is safe to leave (nothing dirty, a save in flight, or the user
   * confirmed the discard).
   */
  export async function confirmDiscard(): Promise<boolean> {
    if (promptDirty && promptSaveStatus !== 'saving') {
      return confirmDialog({
        title: 'Discard prompt changes?',
        message: 'You have unsaved changes to this prompt. Discard them?',
        confirmLabel: 'Discard',
        danger: true,
      });
    }
    return true;
  }

  async function handlePromptSelect(docType: DocType) {
    if (!(await confirmDiscard())) return;
    activePromptKey = docType;
  }

  async function handleDocumentTypeChange(event: Event) {
    const select = event.currentTarget as HTMLSelectElement;
    const requested = select.value as DocType;
    // Keep the native control aligned with the editor while confirming.
    // A cancelled switch does not change reactive state, so explicitly
    // restore the DOM value rather than relying on a Svelte rerender.
    select.value = activePromptKey;
    await handlePromptSelect(requested);
    select.value = activePromptKey;
  }

  async function handlePromptSave() {
    const info = PROMPT_TYPES.find((p) => p.key === activePromptKey)!;
    const gen = promptLoadGen;
    promptSaveStatus = 'saving';
    const isWhitespaceOnly = promptEditorText.trim().length === 0;
    try {
      await settings.updateField(
        info.configField,
        isWhitespaceOnly ? null : promptEditorText,
      );
      // The save itself landed for `info` regardless; only the shared
      // editor flags belong to the CURRENTLY selected prompt — skip them
      // if the user switched away mid-save.
      if (gen !== promptLoadGen) return;
      if (isWhitespaceOnly) {
        await loadPromptEditor(info.key);
        return;
      }
      promptIsCustom = true;
      promptDirty = false;
      promptSaveStatus = 'saved';
      // Clear any prior pending timer so rapid saves don't stack callbacks.
      if (promptStatusTimer) clearTimeout(promptStatusTimer);
      promptStatusTimer = setTimeout(() => {
        promptSaveStatus = 'idle';
        promptStatusTimer = null;
      }, 1500);
    } catch (e) {
      console.error('Failed to save custom prompt:', sanitizedErr(e));
      if (gen === promptLoadGen) promptSaveStatus = 'error';
      toasts.error(`Could not save the prompt: ${formatError(e)}`);
    }
  }

  async function handlePromptReset() {
    const info = PROMPT_TYPES.find((p) => p.key === activePromptKey)!;
    const gen = promptLoadGen;
    if (
      promptIsCustom &&
      !(await confirmDialog({
        title: 'Reset prompt?',
        message:
          'Clear the custom prompt? The selected specialty pack (when it covers this document type) or the built-in default will be used.',
        confirmLabel: 'Reset',
        danger: true,
      }))
    ) {
      return;
    }
    try {
      await settings.updateField(info.configField, null);
    } catch (e) {
      console.error('Failed to reset custom prompt:', sanitizedErr(e));
      if (gen === promptLoadGen) promptSaveStatus = 'error';
      toasts.error(`Could not reset the prompt: ${formatError(e)}`);
      return;
    }
    // Reload through the shared loader: after clearing the custom prompt
    // the PACK prompt (when the selected specialty serves this doc type)
    // must reappear — not just the built-in default. Only when the user
    // did not switch prompts mid-reset (dialog/settings-save await): the
    // captured gen detects a switch, and loading the OLD doc now would put
    // its text under the NEW heading.
    if (gen === promptLoadGen) {
      await loadPromptEditor(info.key);
    }
  }

  $effect(() => {
    void loadPacks();

    const handleFocus = () => {
      if (document.visibilityState !== 'hidden') {
        void loadPacks({ refreshPrompt: true });
      }
    };
    const handleVisibilityChange = () => {
      if (document.visibilityState === 'visible') {
        void loadPacks({ refreshPrompt: true });
      }
    };

    window.addEventListener('focus', handleFocus);
    document.addEventListener('visibilitychange', handleVisibilityChange);
    return () => {
      window.removeEventListener('focus', handleFocus);
      document.removeEventListener('visibilitychange', handleVisibilityChange);
    };
  });

  /** Everything besides the selected doc type that decides which TEXT the
   *  editor shows: whether the committed pack serves this doc type, which
   *  pack it is, and its source (bundled vs user override). A primitive
   *  string, so a wholesale settings.state replacement with unchanged values
   *  yields an equal key and does NOT retrigger the reload effect below —
   *  only a real change (committed specialty switched, pack list arrived,
   *  user override added/removed) does. */
  const editorReloadKey = $derived.by(() => {
    const pack = committedPack;
    return `${packProvides(pack, activePromptKey) ? 'pack' : 'default'}:${pack?.id ?? ''}:${pack?.source ?? ''}`;
  });

  // The doc the editor last loaded content for, and the source key it
  // loaded under — plain bookkeeping (not reactive) so a source-only
  // change can be told apart from a doc-type switch the user already
  // confirmed in handlePromptSelect.
  let loadedDoc: DocType | null = null;
  let loadedSourceKey = '';

  $effect(() => {
    const doc = activePromptKey; // tracked
    const sourceKey = editorReloadKey; // tracked
    const docSwitched = doc !== loadedDoc;
    const sourceSwitched = sourceKey !== loadedSourceKey;
    if (!docSwitched && !sourceSwitched) return;
    loadedDoc = doc;
    loadedSourceKey = sourceKey;
    // A doc-type switch is user-confirmed and must always load; a
    // source-only change (specialty switched, packs arrived) must never
    // clobber unsaved edits — the "Using:" line below the editor still
    // updates either way.
    if (!docSwitched && untrack(() => promptDirty)) return;
    loadPromptEditor(doc);
  });
</script>

<section class="settings-section prompts-section">
  <h2>Prompts &amp; Specialties</h2>
  <p class="section-description">
    View and customize the system prompts sent to the AI for each document type.
    Placeholder tokens are substituted at generation time.
  </p>

  <div class="specialty-section">
    <div class="specialty-header">
      <div class="specialty-header-copy">
        <label for="specialty-select" class="form-label">Specialty</label>
        <p class="section-description">Choose the local prompt pack used for your documents.</p>
      </div>
      <button
        type="button"
        class="btn specialty-refresh-btn"
        onclick={handleRefreshPacks}
        disabled={packsRefreshing}
        title="Re-scan local specialty packs from disk"
      >
        {packsRefreshing ? 'Refreshing…' : 'Refresh'}
      </button>
    </div>

    <select
      id="specialty-select"
      class="specialty-select"
      value={specialtySelectValue}
      onchange={handleSpecialtyChange}
    >
      <option value="">Default — Family Medicine (built-in)</option>
      {#each packs.filter((p) => !p.error && !(p.id === 'family-medicine' && p.source === 'bundled')) as packInfo (packInfo.id)}
        <option value={packInfo.id}>
          {packInfo.icon ? `${packInfo.icon} ` : ''}{packInfo.name} — v{packInfo.version} ({packInfo.source})
        </option>
      {/each}
      {#if settings.state?.specialty && specialtyMissing}
        <option value={settings.state.specialty}>
          {settings.state.specialty} (missing)
        </option>
      {/if}
    </select>

    {#if packsLoadError}
      <p class="specialty-warning">
        Could not load specialty packs: {packsLoadError}
      </p>
    {:else if specialtyMissing}
      <p class="specialty-warning">
        The selected specialty pack is missing or broken — the built-in
        prompts are used until it is restored or the selection is changed.
      </p>
    {:else if selectedPack}
      <div class="specialty-details">
        <p class="specialty-description">{selectedPack.description}</p>
        <p class="specialty-meta">
          Provides prompts for: {packDocLabels(selectedPack)}.
          Document types without a pack prompt use the built-in default.
        </p>
      </div>
      {#if specialtyConflicts.length > 0}
        <p class="specialty-warning">
          Custom prompts are set for
          {specialtyConflicts.map((doc) => PROMPT_TYPES.find((pt) => pt.key === doc)?.label).join(', ')}
          — they override the {selectedPack.name} pack for those documents.
          Reset them below to use the pack.
        </p>
      {/if}
    {/if}

    {#each packs.filter((pk) => pk.error) as broken, i (`${broken.name}\0${broken.id}\0${broken.error}\0${i}`)}
      <p class="specialty-warning">
        Pack folder “{broken.name}” could not be loaded: {broken.error}
      </p>
    {/each}
  </div>

  <div class="specialty-section icd-version-section">
    <label for="icd-version-select" class="form-label">ICD Coding System</label>
    <p class="section-description">
      Choose the offline diagnostic coding standard used for SOAP billing codes and clinical agents.
    </p>

    <select
      id="icd-version-select"
      class="specialty-select"
      value={icdVersionValue}
      onchange={handleIcdVersionChange}
    >
      <option value="icd9">ICD-9 (BC MSP)</option>
      <option value="icd10">ICD-10 (ICD-10-CM)</option>
      <option value="icd11">ICD-11 (WHO MMS)</option>
      {#if icdVersionValue === 'both'}
        <option value="both">ICD-9 + ICD-10 (legacy)</option>
      {/if}
    </select>
  </div>

  <div class="prompts-layout">
    <div class="form-group document-picker">
      <label for="prompt-document-type" class="form-label">Document type</label>
      <select id="prompt-document-type" value={activePromptKey} onchange={handleDocumentTypeChange}>
        {#each PROMPT_TYPES as pt (pt.key)}
          <option value={pt.key}>{pt.label}</option>
        {/each}
      </select>
    </div>

    <div class="prompts-editor">
      {#if promptLoading}
        <div class="prompts-loading">Loading…</div>
      {:else}
        {@const info = PROMPT_TYPES.find((p) => p.key === activePromptKey)}
        <label for="prompt-editor">{info?.label}</label>

        <textarea
          id="prompt-editor"
          class="prompt-textarea"
          bind:value={promptEditorText}
          oninput={() => (promptDirty = true)}
          rows="20"
          spellcheck="false"
        ></textarea>

        {@const currentCustom = settings.state?.[info?.configField ?? 'custom_soap_prompt']}
        {@const currentSource = activeSource(activePromptKey, currentCustom, selectedPack)}
        <div class="prompts-status">
          Using: <strong>{sourceLabel(currentSource, selectedPack)}</strong>
          {#if promptDirty}<span class="dirty-indicator"> (unsaved changes)</span>{/if}
        </div>
        {#if currentSource === 'custom' && packProvides(selectedPack, activePromptKey)}
          <p class="specialty-warning">
            This custom prompt overrides the {selectedPack?.name} pack for this
            document type. Reset below to use the pack.
          </p>
        {:else if currentSource === 'pack'}
          <p class="specialty-note">
            The {selectedPack?.name} pack prompt is shown above — it is what
            generation sends for this document type (placeholder tokens
            substitute at generation time, and the trailing safety rules are
            locked and always appended). Edit and save to create a custom
            prompt that overrides the pack.
          </p>
        {/if}
        {#if activePromptKey === 'letter'}
          <p class="specialty-note">
            Note: Selecting a Letter Audience on the Generate tab overrides both
            custom and specialty letter prompts. Choose “Default (Custom /
            Specialty Prompt)” in the Audience picker to use this prompt.
          </p>
        {/if}

        <div class="prompts-actions">
          <button
            class="btn btn-primary"
            onclick={handlePromptSave}
            disabled={!promptDirty || promptSaveStatus === 'saving'}
          >
            {promptSaveStatus === 'saving' ? 'Saving…' : promptSaveStatus === 'saved' ? 'Saved' : 'Save as custom'}
          </button>
          <button
            class="btn"
            onclick={handlePromptReset}
            disabled={!promptIsCustom && !promptDirty}
          >
            Reset to default
          </button>
        </div>
        <details class="prompts-help">
          <summary><span>Help</span><span class="help-hint">Prompt sources, specialty packs and tokens</span></summary>
          <p>
            Select a specialty prompt pack to tailor every generated document. A
            locked anti-fabrication safety block is always appended to pack prompts
            and cannot be altered. Packs are read from the app's local
            <code>specialties</code> folder only — nothing is downloaded.
          </p>
        {#if info && info.placeholders.length > 0}
          <div class="prompts-placeholders">
            <h4>Available placeholders</h4>
            <ul>
              {#each info.placeholders as ph (ph.token)}
                <li>
                  <code>{ph.token}</code> — {ph.description}
                </li>
              {/each}
            </ul>
          </div>
        {/if}

        </details>
      {/if}
    </div>
  </div>
</section>

<style>
  .specialty-section {
    margin-top: 1rem;
    padding: 0.75rem 1rem;
    background: var(--bg-card);
    border: 1px solid var(--border);
    border-radius: 8px;
    display: flex;
    flex-direction: column;
    gap: 0.5rem;
  }

  .specialty-header {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: 0.75rem;
  }

  .specialty-header-copy {
    display: flex;
    flex-direction: column;
    gap: 0.25rem;
    min-width: 0;
  }

  .specialty-header-copy .section-description {
    margin: 0;
  }

  .specialty-refresh-btn {
    flex-shrink: 0;
  }

  .specialty-select {
    width: 100%;
    min-height: 44px;
    padding: 0.4rem 28px 0.4rem 0.5rem;
    background-color: var(--bg-input);
    color: var(--text-primary);
    border: 1px solid var(--border);
    border-radius: 6px;
    font-size: 0.9rem;
  }

  .specialty-details {
    display: flex;
    flex-direction: column;
    gap: 0.25rem;
  }

  .specialty-description {
    margin: 0;
    color: var(--text-primary);
  }

  .specialty-meta {
    margin: 0;
    font-size: 0.85rem;
    color: var(--text-secondary);
  }

  .specialty-note {
    margin: 0;
    font-size: 0.85rem;
    color: var(--text-secondary);
  }

  .specialty-warning {
    margin: 0;
    font-size: 0.85rem;
    color: var(--warning-text);
  }

  .prompts-layout {
    display: flex;
    flex-direction: column;
    gap: 20px;
    margin-top: 24px;
  }

  .document-picker, .prompts-editor { width: 100%; min-width: 0; }
  .document-picker { display: flex; flex-direction: column; gap: 8px; }
  .document-picker select { min-height: 44px; }
  .prompts-help { border-top: 1px solid var(--border); margin-top: 12px; }
  .prompts-help summary { min-height: 44px; padding: 14px 0; cursor: pointer; font-weight: 600; }
  .prompts-help p, .prompts-help ul { color: var(--text-secondary); line-height: 1.5; }
  .help-hint { display: block; margin-top: 4px; font-size: 13px; font-weight: 400; color: var(--text-secondary); }

  .prompts-editor {
    display: flex;
    flex-direction: column;
    gap: 0.75rem;
  }

  .prompt-textarea {
    width: 100%;
    font-family: var(--font-mono, monospace);
    font-size: 0.85rem;
    line-height: 1.4;
    padding: 0.75rem;
    background: var(--bg-input);
    color: var(--text-primary);
    border: 1px solid var(--border);
    border-radius: 6px;
    resize: vertical;
    min-height: 280px;
  }

  .prompts-placeholders {
    background: var(--bg-card);
    border: 1px solid var(--border);
    border-radius: 6px;
    padding: 0.5rem 0.75rem;
  }

  .prompts-placeholders ul {
    margin: 0.5rem 0 0;
    padding-left: 1.25rem;
  }

  .prompts-placeholders code {
    background: var(--bg-code);
    padding: 0.1rem 0.3rem;
    border-radius: 3px;
    font-size: 0.85rem;
  }

  .prompts-status {
    font-size: 0.9rem;
    color: var(--text-secondary);
  }

  .prompts-status .dirty-indicator {
    color: var(--warning-text);
  }

  .prompts-actions {
    display: flex;
    flex-wrap: wrap;
    gap: 0.5rem;
  }

  .btn {
    padding: 8px 16px;
    font-size: 13px;
    font-weight: 500;
    border-radius: var(--radius-sm);
    cursor: pointer;
    border: 1px solid var(--border);
    background: var(--bg-secondary);
    color: var(--text-primary);
    transition: background-color 0.15s ease, border-color 0.15s ease;
  }

  .btn:hover:not(:disabled) {
    background: var(--bg-hover);
  }

  .btn:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  .btn-primary {
    background: var(--accent-solid);
    color: var(--text-inverse);
    border-color: transparent;
  }

  .btn-primary:hover:not(:disabled) {
    background: var(--accent-solid-hover);
    color: var(--text-inverse);
  }

  .prompts-loading {
    padding: 2rem;
    text-align: center;
    color: var(--text-secondary);
  }
</style>
