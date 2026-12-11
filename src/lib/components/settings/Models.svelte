<script lang="ts">
  import { onMount } from 'svelte';
  import { settings } from '../../stores/settings.svelte';
  import { listModels, setActiveProvider, type ModelInfo } from '../../api/chat';
  import { testLmStudioConnection, testOllamaConnection, testOmlxConnection } from '../../api/settings';
  import { isPairedWithServer } from '../../api/sharing';
  import { officeServedHint, providerStartHint } from '../../utils/providerHints';
  import { formatError } from '../../types/errors';
  import ProviderServerSection from './ProviderServerSection.svelte';
  import ModelOverrideSelect from './ModelOverrideSelect.svelte';
  import Callout from './Callout.svelte';
  import {
    isSpecializedModelId,
    pickDefaultGenerationModel,
    staleFeatureModelFields,
  } from '../../utils/modelOverrides';

  const providerNames: Record<string, string> = { lmstudio: 'LM Studio', ollama: 'Ollama', omlx: 'oMLX' };
  const providerOrder = $derived([
    settings.state.ai_provider,
    ...Object.keys(providerNames).filter((provider) => provider !== settings.state.ai_provider),
  ]);
  const modelOptionsSummary = $derived([
    settings.state.ocr_model ? `OCR: ${settings.state.ocr_model}` : '',
    settings.state.translation_model ? `Translation: ${settings.state.translation_model}` : '',
    settings.state.temperature !== 0.2 ? `Temperature: ${settings.state.temperature.toFixed(1)}` : '',
  ].filter(Boolean).join(' · ') || 'Generation defaults');
  /** The selected generation model is an OCR / speech / embedding model —
   *  it cannot reliably write clinical notes. */
  const generationModelIsSpecialized = $derived(isSpecializedModelId(settings.state.ai_model));

  /** Child sections own validation / connection state. Keep their existing
   * errors visible without changing those contracts or duplicating them.
   * Also handles errors arriving after the user has closed the disclosure. */
  function keepErrorsVisible(node: HTMLDetailsElement) {
    function revealErrors() {
      for (const error of node.querySelectorAll('[role="alert"], .test-error')) {
        let section = error.closest('details');
        while (section && node.contains(section)) {
          section.open = true;
          section = section.parentElement?.closest('details') ?? null;
        }
      }
    }
    const observer = new MutationObserver(revealErrors);
    observer.observe(node, { childList: true, subtree: true, attributes: true, attributeFilter: ['class'] });
    node.addEventListener('toggle', revealErrors, true);
    revealErrors();
    return { destroy() { observer.disconnect(); node.removeEventListener('toggle', revealErrors, true); } };
  }

  let availableModels = $state<ModelInfo[]>([]);
  let modelsLoading = $state(false);
  /** Why the model list couldn't load (provider offline / empty list) —
   * shown with a start-the-server hint so the failure is actionable. */
  let modelsError = $state('');
  /** Paired clients route providers through the office server's proxies;
   * changes which hint we show when a provider is unreachable. */
  let isPaired = $state(false);
  const modelMemory = $state<Record<string, string>>({});
  /** Request token: rapid provider switches resolve out of order — only
   *  the most recent fetch may render its list (same discipline as the
   *  recordings store's load/search). */
  let modelFetchToken = 0;
  /** True from a provider switch's entry to its exit. The refresh button is
   *  disabled meanwhile: a refresh takes a newer fetch token, and the token
   *  a switch claims at entry has to stay the newest until it finishes. */
  let switchInFlight = $state(false);

  /** Which provider server sections are expanded. Only the ACTIVE
   *  provider's section auto-opens; the others stay collapsed (all three
   *  expanded made the pane a wall of mostly-irrelevant host/port fields).
   *  Users can still open any of them manually. */
  let openSections = $state({ lmstudio: false, ollama: false, omlx: false });
  $effect(() => {
    const provider = settings.state.ai_provider;
    openSections = { lmstudio: provider === 'lmstudio', ollama: provider === 'ollama', omlx: provider === 'omlx' };
  });

  async function fetchModelsForProvider(provider: string, token = ++modelFetchToken) {
    modelsLoading = true;
    modelsError = '';
    try {
      const models = await listModels(provider);
      if (token !== modelFetchToken) return []; // superseded mid-flight
      availableModels = models;
      return models;
    } catch (e) {
      if (token !== modelFetchToken) return []; // superseded mid-flight
      console.error('Failed to fetch models:', e);
      availableModels = [];
      // Surface why: the backend error carries the provider name and the
      // endpoint URL it tried (e.g. "Ollama at http://… is offline").
      modelsError = formatError(e) || 'Could not fetch the model list.';
      return [];
    } finally {
      if (token === modelFetchToken) modelsLoading = false;
    }
  }

  onMount(async () => {
    if (settings.state.ai_provider && settings.state.ai_model) {
      modelMemory[settings.state.ai_provider] = settings.state.ai_model;
    }
    isPaired = await isPairedWithServer().catch(() => false);
    // A provider switch already in flight owns the fetch token and loads
    // its own list; a mount-time fetch started now would supersede it.
    if (switchInFlight) return;
    try {
      await fetchModelsForProvider(settings.state.ai_provider);
    } catch (e) {
      console.error('Settings init: fetchModelsForProvider failed:', e);
    }
  });

  async function handleAiProviderChange(e: Event) {
    const newProvider = (e.target as HTMLSelectElement).value;
    // A switch owns the fetch token from the moment the user makes it —
    // before any await. The serialized settings saves resolve in order, but
    // the provider-activation IPC does not: a switch that claimed its token
    // only after those awaits could resume late, hold the NEWEST token, and
    // overwrite the model — and clear the overrides — of a provider the
    // user had already left. Every continuation below re-checks it.
    const token = ++modelFetchToken;
    const superseded = () => token !== modelFetchToken;
    switchInFlight = true;
    const oldProvider = settings.state.ai_provider;
    if (oldProvider && settings.state.ai_model) {
      modelMemory[oldProvider] = settings.state.ai_model;
    }
    try {
    await settings.updateField('ai_provider', newProvider);
    if (superseded()) return;
    await setActiveProvider(newProvider);
    if (superseded()) return;
    const models = await fetchModelsForProvider(newProvider, token);
    if (superseded()) return; // superseded mid-flight
    const remembered = modelMemory[newProvider];
    if (remembered && !isSpecializedModelId(remembered) && models.some((m) => m.id === remembered)) {
      await settings.updateField('ai_model', remembered);
    } else if (models.length > 0) {
      // Never the alphabetically-first id: an OCR / speech / embedding model
      // can sort first and cannot write clinical notes.
      await settings.updateField('ai_model', pickDefaultGenerationModel(models));
    } else {
      // No models on the new provider: leaving the OLD provider's model id
      // in place would send a foreign model name to every generation
      // (404 on oMLX, wrong model on Ollama). Clear it; the offline hint
      // tells the user why the dropdown is empty.
      await settings.updateField('ai_model', '');
    }
    if (superseded()) return;
    // Per-feature overrides (OCR, translation) from the old provider's list
    // aren't offered by the new one and would silently 404 at request time.
    // Re-checked before EACH clear: this list was computed for this
    // switch's provider, and a later switch may already have moved to one
    // that offers the override.
    for (const field of staleFeatureModelFields(models, settings.state)) {
      if (superseded()) return;
      await settings.updateField(field, null);
    }
    } catch (err) {
      // A superseded switch's failure (e.g. its save was rolled back) is
      // not the user's to see: the provider they moved to is what matters.
      if (!superseded() && !settings.saveError) modelsError = formatError(err);
    } finally {
      // The CURRENT switch owns the pane's loading state from the moment it
      // claimed the fetch token: that claim invalidated whatever fetch was
      // in flight, whose own cleanup now refuses to clear `modelsLoading`.
      // So every exit of the current switch releases both flags — including
      // a failed save or activation BEFORE its own fetch starts, which would
      // otherwise strand the Model select and the Refresh button on
      // "Loading models…" with the failure hidden behind the spinner.
      // A superseded switch leaves both to the switch that superseded it.
      if (token === modelFetchToken) {
        switchInFlight = false;
        modelsLoading = false;
      }
    }
  }

  async function handleAiModelChange(e: Event) {
    const value = (e.target as HTMLSelectElement).value;
    try {
      await settings.updateField('ai_model', value);
      modelMemory[settings.state.ai_provider] = value;
    } catch { /* SettingsContent shows saveError. */ }
  }

  /** Live drag value — the temperature persists on release, not per tick
   *  (every oninput tick would queue a full-config IPC save). */
  let temperatureDraft = $state(settings.state.temperature);
  $effect(() => { temperatureDraft = settings.state.temperature; });

  async function handleTemperatureCommit() {
    try { await settings.updateField('temperature', temperatureDraft); }
    catch { temperatureDraft = settings.state.temperature; }
  }
</script>

<section class="settings-section">
  <h3 class="section-title">AI Models</h3>

  <div class="form-group">
    <label for="ai-provider" class="form-label">AI Provider</label>
    <select
      id="ai-provider"
      value={settings.state.ai_provider}
      onchange={handleAiProviderChange}
    >
      <option value="lmstudio">LM Studio</option>
      <option value="ollama">Ollama</option>
      <option value="omlx">oMLX</option>
    </select>
  </div>

  <div class="form-group">
    <label for="ai-model" class="form-label">Model</label>
    <div class="model-select-row">
      <select
        id="ai-model"
        value={settings.state.ai_model}
        onchange={handleAiModelChange}
        disabled={modelsLoading}
      >
        {#if modelsLoading}
          <option value="">Loading models…</option>
        {:else if availableModels.length === 0}
          <option value="">{modelsError ? 'Could not load models' : 'No models available'}</option>
        {:else}
          {#each availableModels as model (model.id)}
            <option value={model.id}>{model.name}</option>
          {/each}
        {/if}
      </select>
      <button
        class="btn-refresh"
        onclick={() => fetchModelsForProvider(settings.state.ai_provider)}
        disabled={modelsLoading || switchInFlight}
        title="Refresh model list"
      >
        {modelsLoading ? '…' : '↻'}
      </button>
    </div>
    {#if generationModelIsSpecialized}
      <Callout kind="warning">
        <p class="generation-model-warning">
          <strong>{settings.state.ai_model}</strong> is an OCR / specialized model, not a general
          chat model — it cannot reliably write clinical notes. Choose a general chat model above.
          To use it for document extraction, select it under Model options → OCR / Vision Model.
        </p>
      </Callout>
    {/if}
    {#if modelsError && !modelsLoading}
      <Callout kind="warning">
        <p class="model-list-error-message">{modelsError}</p>
        <p class="model-list-error-hint">
          {isPaired
            ? officeServedHint(settings.state.ai_provider)
            : providerStartHint(settings.state.ai_provider)}
        </p>
      </Callout>
    {/if}
  </div>

  <details class="settings-disclosure">
    <summary><span>Model options</span><span class="disclosure-hint">{modelOptionsSummary}</span></summary>
  <ModelOverrideSelect
    id="ocr-model"
    label="OCR / Vision Model"
    field="ocr_model"
    hint="Vision model for extracting text from dropped documents (e.g. glm-ocr).
      If not set, the generation model is used."
    models={availableModels}
  />

  <ModelOverrideSelect
    id="translation-model"
    label="Translation Model"
    field="translation_model"
    hint="Model used by the Translate tab. Conversational translation needs far
      less model than note generation — a small (1-4 B) model here makes live
      utterance turnaround much faster. If not set, the generation model is used."
    models={availableModels}
  />

  <div class="form-group">
    <label for="temperature" class="form-label">
      Temperature
      <span class="value-display">{temperatureDraft.toFixed(1)}</span>
    </label>
    <input
      id="temperature"
      type="range"
      min="0"
      max="2"
      step="0.1"
      value={temperatureDraft}
      oninput={(e: Event) => {
        temperatureDraft = parseFloat((e.target as HTMLInputElement).value);
      }}
      onchange={handleTemperatureCommit}
      class="range-input"
    />
    <div class="range-labels">
      <span>0 (Precise)</span>
      <span>2 (Creative)</span>
    </div>
  </div>

  </details>

  <details class="settings-disclosure" use:keepErrorsVisible>
    <summary><span>Server configuration</span><span class="disclosure-hint">{providerNames[settings.state.ai_provider]} · host, port, authentication &amp; thinking</span></summary>
    {#snippet lmstudioServer()}
  <details class="provider-section" bind:open={openSections.lmstudio}>
    <summary>LM Studio Server</summary>
    <ProviderServerSection
      idPrefix="lmstudio"
      title="LM Studio Server"
      hideTitle
      hostField="lmstudio_host"
      portField="lmstudio_port"
      defaultPort={1234}
      apiKeySlot="lmstudio_api_key"
      testConnection={testLmStudioConnection}
      thinkingField="lmstudio_disable_thinking"
    >
    {#snippet hint()}
      Configure the LM Studio server address. Use <code>localhost</code> if LM Studio runs on this
      machine, or enter a remote IP for a network server.
    {/snippet}
      {#snippet thinkingHint()}
      Skips the minutes-long reasoning/"thinking" phase on models like Qwen3 before they write a
      SOAP note. LM Studio ignores API thinking parameters, so FerriScribe injects a pre-closed
      think block instead. For a fix that covers every app, edit the model's Prompt Template in LM
      Studio (Model Settings → Prompt Template, add
      <code>{'{%- set enable_thinking = false %}'}</code>).
      {/snippet}
  </ProviderServerSection>
  </details>
    {/snippet}
    {#snippet ollamaServer()}
  <details class="provider-section" bind:open={openSections.ollama}>
    <summary>Ollama Server</summary>
    <ProviderServerSection
      idPrefix="ollama"
      title="Ollama Server"
      hideTitle
      hostField="ollama_host"
      portField="ollama_port"
      defaultPort={11434}
      apiKeySlot="ollama_api_key"
      testConnection={testOllamaConnection}
      thinkingField="ollama_disable_thinking"
    >
      {#snippet hint()}
      Configure the Ollama server address. Use <code>localhost</code> if Ollama runs on this
      machine, or enter a remote IP / Tailscale hostname for a network server.
      {/snippet}
      {#snippet thinkingHint()}
      Skips the minutes-long reasoning/"thinking" phase on models like Qwen3 before they write a
      SOAP note. Sends <code>reasoning_effort: "none"</code> to Ollama's OpenAI-compatible endpoint.
      {/snippet}
  </ProviderServerSection>
  </details>
    {/snippet}
    {#snippet omlxServer()}
  <details class="provider-section" bind:open={openSections.omlx}>
    <summary>oMLX Server</summary>
    <ProviderServerSection
      idPrefix="omlx"
      title="oMLX Server"
      hideTitle
      hostField="omlx_host"
      portField="omlx_port"
      defaultPort={8000}
      apiKeySlot="omlx_api_key"
      testConnection={testOmlxConnection}
      thinkingField="omlx_disable_thinking"
    >
      {#snippet hint()}
      Configure the oMLX server address (MLX inference for Apple Silicon). Use
      <code>localhost</code> if oMLX runs on this machine, or enter a remote IP for a network
      server.
      {/snippet}
      {#snippet thinkingHint()}
      Skips the minutes-long reasoning/"thinking" phase on models like Qwen3 before they write a
      SOAP note. oMLX ignores API thinking parameters, so FerriScribe injects a pre-closed think
      block instead.
      {/snippet}
  </ProviderServerSection>
  </details>
    {/snippet}
    {#each providerOrder as provider (provider)}
      {#if provider === 'lmstudio'}{@render lmstudioServer()}
      {:else if provider === 'ollama'}{@render ollamaServer()}
      {:else}{@render omlxServer()}{/if}
    {/each}
  </details>
</section>

<style>
  .settings-disclosure {
    border-top: 1px solid var(--border);
    margin-top: 24px;
  }

  .settings-disclosure > summary {
    padding: 14px 0;
    min-height: 44px;
    cursor: pointer;
    color: var(--text-primary);
    font-weight: 600;
  }

  .disclosure-hint {
    display: block;
    margin-top: 4px;
    color: var(--text-secondary);
    font-size: 13px;
    font-weight: 400;
    overflow-wrap: anywhere;
  }

  .settings-section :global(.form-hint),
  .settings-section :global(.subsection-hint) { color: var(--text-secondary); }

  .provider-section {
    border-top: 1px solid var(--border);
    margin-top: 20px;
  }

  .provider-section summary {
    cursor: pointer;
    font-size: 14px;
    font-weight: 600;
    color: var(--text-primary);
    padding: 12px 0;
    min-height: 44px;
    user-select: none;
  }

  .provider-section[open] summary {
    padding-bottom: 0;
  }

  .model-select-row {
    display: flex;
    gap: 8px;
    align-items: center;
  }

  .model-select-row select {
    flex: 1;
  }

  .btn-refresh {
    flex-shrink: 0;
    width: 44px;
    height: 44px;
    display: flex;
    align-items: center;
    justify-content: center;
    font-size: 16px;
    color: var(--text-secondary);
    background-color: var(--bg-tertiary, #374151);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    cursor: pointer;
    transition: background-color 0.15s ease, color 0.15s ease;
  }

  .btn-refresh:hover:not(:disabled) {
    background-color: var(--bg-hover);
    color: var(--text-primary);
  }

  .btn-refresh:disabled {
    opacity: 0.5;
    cursor: default;
  }

  .value-display {
    font-size: 12px;
    font-weight: 600;
    color: var(--accent-solid);
    background-color: var(--accent-light);
    padding: 1px 6px;
    border-radius: var(--radius-sm);
  }

  .range-input {
    width: 100%;
    padding: 0;
    border: none;
    background: none;
    box-shadow: none;
    accent-color: var(--accent);
    cursor: pointer;
    height: 20px;
  }

  .range-input:focus {
    box-shadow: none;
    border-color: transparent;
  }

  .range-labels {
    display: flex;
    justify-content: space-between;
    font-size: 11px;
    color: var(--text-secondary);
  }

  .model-list-error-message {
    margin: 0;
  }

  .generation-model-warning {
    margin: 0;
  }

  .model-list-error-hint {
    margin: 4px 0 0;
    font-weight: 600;
  }
</style>
