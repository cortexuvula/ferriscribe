<script lang="ts">
  import { onDestroy, onMount, untrack } from 'svelte';
  import { settings } from '../../stores/settings.svelte';
  import { providerBusy } from '../../stores/providerBusy.svelte';
  import { listModels, setActiveProvider, type ModelInfo } from '../../api/chat';
  import {
    testLmStudioConnection,
    testOllamaConnection,
    testOmlxConnection,
  } from '../../api/settings';
  import {
    getRemoteAiCapabilities,
    pairedConnection,
    usePairedAiProvider,
    type AiProviderId,
    type RemoteAiCapabilities,
    type RemoteAiModelCapability,
    type RemoteAiProviderStatus,
  } from '../../api/sharing';
  import { buildRemoteAiSnapshot, remoteAi } from '../../stores/remoteAi.svelte';
  import {
    officeServedHint,
    providerConcurrencyHint,
    providerLabel,
    providerStartHint,
  } from '../../utils/providerHints';
  import { formatError } from '../../types/errors';
  import { useTestConnection } from '../../composables/useTestConnection.svelte';
  import {
    useCredentialIdentity,
    type CredentialIdentityHandle,
  } from '../../composables/useCredentialIdentity.svelte';
  import type { AppConfig } from '../../types';
  import ProviderServerSection from './ProviderServerSection.svelte';
  import ModelOverrideSelect from './ModelOverrideSelect.svelte';
  import Callout from './Callout.svelte';
  import {
    isSpecializedModelId,
    pickDefaultGenerationModel,
    staleFeatureModelFields,
  } from '../../utils/modelOverrides';

  const PROVIDER_IDS: readonly AiProviderId[] = ['lmstudio', 'ollama', 'omlx'];
  const providerNames: Record<AiProviderId, string> = {
    lmstudio: 'LM Studio',
    ollama: 'Ollama',
    omlx: 'oMLX',
  };

  function isAiProviderId(value: string): value is AiProviderId {
    return value === 'ollama' || value === 'lmstudio' || value === 'omlx';
  }

  /** Per-provider keychain credential identity state machines (exact mirror of
   *  SttRemoteSection's fe686839 design — no-op bearer re-saves and failed
   *  writes never bump identity; real key changes and "" clears bump it). */
  const credentials: Record<AiProviderId, CredentialIdentityHandle> = {
    ollama: useCredentialIdentity('ollama_api_key'),
    lmstudio: useCredentialIdentity('lmstudio_api_key'),
    omlx: useCredentialIdentity('omlx_api_key'),
  };

  const test = useTestConnection();

  function activeEndpointIdentity(cfg: AppConfig): string {
    const provider = cfg.ai_provider;
    if (provider === 'ollama') {
      return `ollama\0${cfg.ollama_host ?? ''}\0${cfg.ollama_port ?? 0}\0${credentials.ollama.identity}`;
    }
    if (provider === 'omlx') {
      return `omlx\0${cfg.omlx_host ?? ''}\0${cfg.omlx_port ?? 0}\0${credentials.omlx.identity}`;
    }
    return `${provider}\0${cfg.lmstudio_host ?? ''}\0${cfg.lmstudio_port ?? 0}\0${credentials.lmstudio.identity}`;
  }

  /** Identity of the persisted active AI provider endpoint + credential.
   *  Scopes `lastObservation` across transient discovery failures so a real
   *  provider/host/port/credential change invalidates it synchronously. */
  const endpointIdentity = $derived(activeEndpointIdentity(settings.committedState ?? settings.state));

  type OwnershipObservation =
    | { kind: 'paired'; identity: string; document: RemoteAiCapabilities; serverLabel: string }
    | { kind: 'custom'; identity: string };

  /** Last positively observed ownership, scoped to the exact endpoint/key
   *  identity it was observed on. Preserved across transient `'load'` failures
   *  (`capabilities === null`), invalidated immediately when provider/host/port
   *  or credential identity changes. */
  let lastObservation = $state<OwnershipObservation | null>(null);
  const scopedObservation = $derived<OwnershipObservation | null>(
    lastObservation?.identity === endpointIdentity ? lastObservation : null,
  );

  /** Current paired AI capability document; `null` until first fetch answers
   *  and after a failed `'load'` fetch. */
  let capabilities = $state<RemoteAiCapabilities | null>(null);
  let serverLabel = $state('');
  let loading = $state(false);
  /** True once any fetch has answered. Only the FIRST fetch withholds the UI
   *  behind "Checking your office server…" — later refetches never blink. */
  let answered = $state(false);
  let capabilitiesError = $state('');
  let providerSwitchError = $state('');

  /** Generation token for atomic capability discovery / paired probing. */
  let fetchToken = 0;
  let disposed = false;

  /** True while the connection status on show belongs to the paired probe. */
  let statusFromProbe = false;

  function retireProbeStatus(): void {
    if (!statusFromProbe) return;
    statusFromProbe = false;
    test.reset();
  }

  /** True only while the active AI provider is owned by the paired server. */
  const usesPairedServer = $derived(
    capabilities?.uses_paired_server === true && capabilities?.active_uses_paired_server !== false,
  );

  /** True when the active endpoint is paired (live or preserved across a
   *  transient refresh outage on the same unchanged endpoint/credential).
   *  Deliberately false when paired with a server but the active provider is
   *  custom-overridden (`scopedObservation.kind === 'custom'`). */
  const isEffectivelyPaired = $derived(
    usesPairedServer || scopedObservation?.kind === 'paired',
  );

  const pairedCapabilities = $derived<RemoteAiCapabilities | null>(
    usesPairedServer ? capabilities : null,
  );

  const activeProviderCap = $derived<RemoteAiProviderStatus | null>(
    pairedCapabilities?.providers.find((p) => p.id === settings.state.ai_provider) ?? null,
  );

  // Manual (unpaired / custom) model list state.
  let availableModels = $state<ModelInfo[]>([]);
  let modelsLoading = $state(false);
  let modelsError = $state('');
  const modelMemory = $state<Record<string, string>>({});
  let modelFetchToken = 0;
  let switchInFlight = $state(false);
  let manualModelsLoaded = false;
  let lastManualModelsIdentity = '';

  const providerOrder = $derived<AiProviderId[]>([
    ...(isAiProviderId(settings.state.ai_provider) ? [settings.state.ai_provider] : []),
    ...PROVIDER_IDS.filter((provider) => provider !== settings.state.ai_provider),
  ]);

  const modelOptionsSummary = $derived(
    [
      settings.state.ocr_model ? `OCR: ${settings.state.ocr_model}` : '',
      settings.state.translation_model ? `Translation: ${settings.state.translation_model}` : '',
      settings.state.temperature !== 0.2 ? `Temperature: ${settings.state.temperature.toFixed(1)}` : '',
    ]
      .filter(Boolean)
      .join(' · ') || 'Generation defaults',
  );

  const generationModelIsSpecialized = $derived(isSpecializedModelId(settings.state.ai_model));

  /** Models shown in the generation picker in paired mode. */
  const pairedActiveModels = $derived<RemoteAiModelCapability[]>(
    activeProviderCap?.models ?? [],
  );

  /** True when the client's saved `ai_model` is not offered by the active
   *  paired provider while that provider is running and reporting models. */
  const savedGenerationModelUnavailable = $derived(
    usesPairedServer &&
      activeProviderCap !== null &&
      activeProviderCap.available &&
      settings.state.ai_model !== '' &&
      !pairedActiveModels.some((m) => m.id === settings.state.ai_model),
  );

  /** True when the client's saved `ocr_model` is not offered by the active
   *  paired provider while that provider is available. */
  const savedOcrModelUnavailable = $derived(
    usesPairedServer &&
      activeProviderCap !== null &&
      activeProviderCap.available &&
      settings.state.ocr_model !== null &&
      settings.state.ocr_model !== '' &&
      !pairedActiveModels.some((m) => m.id === settings.state.ocr_model),
  );

  /** True when the client's saved `translation_model` is not offered by the
   *  active paired provider while that provider is available. */
  const savedTranslationModelUnavailable = $derived(
    usesPairedServer &&
      activeProviderCap !== null &&
      activeProviderCap.available &&
      settings.state.translation_model !== null &&
      settings.state.translation_model !== '' &&
      !pairedActiveModels.some((m) => m.id === settings.state.translation_model),
  );

  /** True when the saved `translation_model` names a specialized non-chat
   *  model (e.g. OCR, embedding, speech) that cannot translate text. */
  const translationModelIsSpecialized = $derived(
    settings.state.translation_model !== null &&
      settings.state.translation_model !== '' &&
      isSpecializedModelId(settings.state.translation_model),
  );

  /** Dedicated OCR default configured on the office server for the active
   *  provider, when it differs from an unset or stale client `ocr_model`. */
  const suggestedServerOcrModel = $derived<string | null>(
    usesPairedServer &&
      pairedCapabilities?.ocr.configured_on_server &&
      pairedCapabilities.ocr.default_model &&
      pairedCapabilities.ocr.provider === settings.state.ai_provider &&
      pairedActiveModels.some((m) => m.id === pairedCapabilities.ocr.default_model) &&
      (settings.state.ocr_model === null || savedOcrModelUnavailable)
      ? pairedCapabilities.ocr.default_model
      : null,
  );

  /** Models presented to the OCR / Vision Model select. In paired mode,
   *  server OCR defaults and OCR/VLM-tagged models are clearly annotated. */
  const ocrSelectModels = $derived<Array<{ id: string; name: string }>>(
    usesPairedServer
      ? pairedActiveModels.map((model) => {
          const isServerOcrDefault =
            pairedCapabilities?.ocr.configured_on_server &&
            pairedCapabilities.ocr.provider === settings.state.ai_provider &&
            pairedCapabilities.ocr.default_model === model.id;
          if (isServerOcrDefault) {
            return { id: model.id, name: `${model.name} — Office server OCR default` };
          }
          if (model.ocr) {
            return { id: model.id, name: `${model.name} (OCR / Vision)` };
          }
          return { id: model.id, name: model.name };
        })
      : availableModels,
  );

  /** Models presented to the Translation Model select. Only annotate the
   *  office server's default translation model when viewing the server's
   *  active provider (avoids mislabeling another provider on id collision). */
  const translationSelectModels = $derived<Array<{ id: string; name: string }>>(
    usesPairedServer
      ? pairedActiveModels.map((model) => {
          if (
            activeProviderCap?.active &&
            pairedCapabilities?.active_provider === settings.state.ai_provider &&
            pairedCapabilities?.default_translation_model &&
            pairedCapabilities.default_translation_model === model.id
          ) {
            return { id: model.id, name: `${model.name} — Office server default` };
          }
          return { id: model.id, name: model.name };
        })
      : availableModels,
  );

  /** Advertised paired providers that are pairing-owned or adoptable from
   *  the office server but are currently offline / not running. */
  const offlinePairedProviders = $derived<RemoteAiProviderStatus[]>(
    pairedCapabilities?.providers.filter(
      (provider) =>
        (provider.owned_by_pairing || provider.adoptable_from_pairing) && !provider.available,
    ) ?? [],
  );

  function pairedProviderOptionLabel(id: AiProviderId): string {
    const base = providerNames[id];
    const cap = pairedCapabilities?.providers.find((p) => p.id === id);
    const isPairedServed = cap ? cap.owned_by_pairing || cap.adoptable_from_pairing : false;
    if (!cap || !isPairedServed) {
      return `${base} — Local / custom`;
    }
    if (!cap.available) {
      return `${base} — Office server (offline)`;
    }
    if (cap.active && pairedCapabilities?.active_provider === id) {
      return `${base} — Office server default`;
    }
    return `${base} — Office server`;
  }

  function isProviderPairedOwned(id: AiProviderId): boolean {
    if (!usesPairedServer) return false;
    return pairedCapabilities?.providers.some((p) => p.id === id && p.owned_by_pairing) ?? false;
  }

  let openSections = $state<Record<AiProviderId, boolean>>({
    lmstudio: false,
    ollama: false,
    omlx: false,
  });
  $effect(() => {
    const provider = settings.state.ai_provider;
    openSections = {
      lmstudio: provider === 'lmstudio',
      ollama: provider === 'ollama',
      omlx: provider === 'omlx',
    };
  });

  /** Keep child validation / connection errors visible without letting parent
   *  paired errors open the collapsed manual disclosure. */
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
    observer.observe(node, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ['class'],
    });
    node.addEventListener('toggle', revealErrors, true);
    revealErrors();
    return {
      destroy() {
        observer.disconnect();
        node.removeEventListener('toggle', revealErrors, true);
      },
    };
  }

  async function fetchModelsForProvider(
    provider: string,
    token = ++modelFetchToken,
  ): Promise<ModelInfo[]> {
    modelsLoading = true;
    modelsError = '';
    try {
      const models = await listModels(provider);
      if (disposed || token !== modelFetchToken) return [];
      availableModels = models;
      manualModelsLoaded = true;
      lastManualModelsIdentity = endpointIdentity;
      return models;
    } catch (e) {
      if (disposed || token !== modelFetchToken) return [];
      console.error('Failed to fetch models:', e);
      availableModels = [];
      manualModelsLoaded = true;
      lastManualModelsIdentity = endpointIdentity;
      modelsError = formatError(e) || 'Could not fetch the model list.';
      return [];
    } finally {
      if (!disposed && token === modelFetchToken) modelsLoading = false;
    }
  }

  /** ONE capability fetch + synchronous publication owning `fetchToken`.
   *  Every writer — mount, save landing, Refresh, Test Connection, Save key —
   *  passes through here so freshness/identity checks and state publication
   *  execute in ONE synchronous turn after the last `await`. */
  async function fetchAndPublishCapabilities(
    mode: 'load' | 'probe',
  ): Promise<RemoteAiCapabilities | null> {
    const token = ++fetchToken;
    const identity = endpointIdentity;
    loading = true;
    capabilitiesError = '';
    try {
      const result = await getRemoteAiCapabilities();
      const usesPaired =
        result.uses_paired_server === true && result.active_uses_paired_server !== false;
      const resolvedLabel =
        result.server_label ||
        (usesPaired ? (await pairedConnection().catch(() => null))?.label ?? '' : '');

      // Final freshness/identity check and publication execute synchronously
      // after the last await — zero inter-continuation gap.
      if (disposed || token !== fetchToken) return null;
      if (identity !== endpointIdentity) {
        // S9-1: Endpoint or credential epoch moved while this fetch was in
        // flight — discard the stale observation and schedule a replacement
        // fetch under the current identity if nothing newer superseded us.
        queueMicrotask(() => {
          if (!disposed && token === fetchToken) void loadCapabilities();
        });
        return null;
      }

      capabilities = result;
      serverLabel = resolvedLabel;
      lastObservation = usesPaired
        ? { kind: 'paired', identity, document: result, serverLabel: resolvedLabel }
        : { kind: 'custom', identity };
      credentials.ollama.acknowledgeAuthoritativeFetch(token);
      credentials.lmstudio.acknowledgeAuthoritativeFetch(token);
      credentials.omlx.acknowledgeAuthoritativeFetch(token);
      if (mode === 'load') retireProbeStatus();

      const committed = settings.committedState ?? settings.state;
      remoteAi.publish(buildRemoteAiSnapshot(result, committed, resolvedLabel));

      // In manual/unpaired mode, ensure the model list matches the active
      // manual endpoint without clobbering an in-flight provider switch.
      if (!usesPaired && !switchInFlight && (!manualModelsLoaded || lastManualModelsIdentity !== identity)) {
        void fetchModelsForProvider(settings.state.ai_provider);
      }
      return result;
    } catch (err) {
      if (disposed || token !== fetchToken) return null;
      if (mode === 'load') {
        capabilities = null;
        serverLabel = '';
        capabilitiesError = formatError(err) || 'Could not read the office server.';
        retireProbeStatus();
        if (!switchInFlight && !manualModelsLoaded) {
          void fetchModelsForProvider(settings.state.ai_provider);
        }
        return null;
      }
      throw err;
    } finally {
      if (!disposed && token === fetchToken) {
        loading = false;
        answered = true;
      }
    }
  }

  async function loadCapabilities(): Promise<void> {
    await fetchAndPublishCapabilities('load');
  }

  /** After a keychain API key has been SAVED: re-read ownership. Keychain
   *  writes are not settings saves, so the reactive effect never sees them. */
  async function reloadAfterSave(): Promise<void> {
    statusFromProbe = false;
    test.reset();
    await loadCapabilities();
  }

  function handleManualEndpointChanged(): void {
    statusFromProbe = false;
    test.reset();
  }

  /** Pairing-aware connection test: resolves the pairing's own endpoint and
   *  bearer through the backend capability path, never depending on manual
   *  keychain reads. */
  async function probePairedServer(): Promise<string | null> {
    const document = await fetchAndPublishCapabilities('probe');
    if (!document) return null;
    if (!document.uses_paired_server || document.active_uses_paired_server === false) {
      throw new Error('The paired office server is no longer used for AI models.');
    }
    const offered = document.providers
      .filter((provider) => provider.available)
      .map((provider) => {
        const count = provider.models.length;
        return `${provider.label} (${count} ${count === 1 ? 'model' : 'models'})`;
      });
    return `Connected \u{2014} ${offered.join(', ') || 'no providers'} available`;
  }

  // Fetch on mount and whenever active provider, its host/port, or pendingSaves
  // changes. Pending saves update `settings.state` optimistically before the
  // backend commits; the refetch when `pendingSaves` returns to 0 observes the
  // persisted state.
  $effect(() => {
    const provider = settings.state.ai_provider;
    void provider;
    if (provider === 'ollama') {
      void settings.state.ollama_host;
      void settings.state.ollama_port;
    } else if (provider === 'omlx') {
      void settings.state.omlx_host;
      void settings.state.omlx_port;
    } else {
      void settings.state.lmstudio_host;
      void settings.state.lmstudio_port;
    }
    void settings.pendingSaves;
    untrack(() => {
      void loadCapabilities();
    });
  });

  // Keep persistent `remoteAi` effective model fields in sync when the user
  // updates `ai_model` or `ocr_model` inside Settings while paired.
  $effect(() => {
    const model = settings.state.ai_model;
    const ocrModel = settings.state.ocr_model;
    if (usesPairedServer && capabilities) {
      const committed = settings.committedState ?? settings.state;
      remoteAi.publish(
        buildRemoteAiSnapshot(
          capabilities,
          { ...committed, ai_model: model, ocr_model: ocrModel },
          serverLabel,
        ),
      );
    }
  });

  onMount(() => {
    if (settings.state.ai_provider && settings.state.ai_model) {
      modelMemory[settings.state.ai_provider] = settings.state.ai_model;
    }
    void credentials.ollama.loadBaseline();
    void credentials.lmstudio.loadBaseline();
    void credentials.omlx.loadBaseline();
  });

  onDestroy(() => {
    disposed = true;
    credentials.ollama.dispose();
    credentials.lmstudio.dispose();
    credentials.omlx.dispose();
  });

  function applyCommittedConfig(config: AppConfig): Promise<void> | void {
    if (typeof settings.applyCommitted === 'function') {
      settings.applyCommitted(config);
      return;
    }
    if (typeof settings.load === 'function') {
      return settings.load().then(() => undefined);
    }
    Object.assign(settings.state, config);
  }

  async function handleAiProviderChange(e: Event) {
    const newProvider = (e.target as HTMLSelectElement).value;
    const token = ++modelFetchToken;
    const superseded = () => disposed || token !== modelFetchToken;
    switchInFlight = true;
    providerSwitchError = '';
    const oldProvider = settings.state.ai_provider;
    if (oldProvider && settings.state.ai_model) {
      modelMemory[oldProvider] = settings.state.ai_model;
    }

    // Check if switching to a paired or adoptable office-server provider.
    const targetPairedCap =
      usesPairedServer && isAiProviderId(newProvider)
        ? pairedCapabilities?.providers.find(
            (p) => p.id === newProvider && (p.owned_by_pairing || p.adoptable_from_pairing),
          ) ?? null
        : null;

    try {
      if (targetPairedCap && isAiProviderId(newProvider)) {
        const models = targetPairedCap.models;
        const remembered = modelMemory[newProvider];
        let chosenModel: string | null = null;
        if (remembered && !isSpecializedModelId(remembered) && models.some((m) => m.id === remembered)) {
          chosenModel = remembered;
        } else if (
          pairedCapabilities?.active_provider === newProvider &&
          pairedCapabilities.default_model &&
          models.some((m) => m.id === pairedCapabilities.default_model)
        ) {
          chosenModel = pairedCapabilities.default_model;
        } else if (models.length > 0) {
          const clinical = models.find((m) => m.clinical);
          chosenModel = clinical?.id ?? pickDefaultGenerationModel(models);
        }

        // Preserve a valid existing ocr_model / translation_model; only clear if
        // stale on the new paired provider (when models are known). Never touch
        // an unset null.
        const currentOcr = settings.state.ocr_model;
        let ocrModelArg: string | null | undefined = undefined;
        if (currentOcr !== null && models.length > 0 && !models.some((m) => m.id === currentOcr)) {
          ocrModelArg = null;
        }

        const currentTranslation = settings.state.translation_model;
        let translationModelArg: string | null | undefined = undefined;
        if (
          currentTranslation !== null &&
          models.length > 0 &&
          !models.some((m) => m.id === currentTranslation)
        ) {
          translationModelArg = null;
        }

        const updatedConfig = await usePairedAiProvider(
          newProvider,
          chosenModel,
          ocrModelArg,
          translationModelArg,
        );
        if (superseded()) return;
        await applyCommittedConfig(updatedConfig);
        if (superseded()) return;

        // Defense-in-depth: clear stale translation_model if an older server
        // ignored the optional translationModel argument.
        if (
          models.length > 0 &&
          updatedConfig.translation_model !== null &&
          !models.some((m) => m.id === updatedConfig.translation_model)
        ) {
          if (superseded()) return;
          await settings.updateField('translation_model', null);
        }
        if (superseded()) return;

        // Refresh keychain baseline for the adopted provider (backend wrote pairing bearer).
        void credentials[newProvider].syncBaseline();
        await loadCapabilities();
        return;
      }

      // Manual / custom / unpaired provider switch (exact Models.svelte race-safe flow).
      await settings.updateField('ai_provider', newProvider);
      if (superseded()) return;
      await setActiveProvider(newProvider);
      if (superseded()) return;
      const models = await fetchModelsForProvider(newProvider, token);
      if (superseded()) return;
      const remembered = modelMemory[newProvider];
      if (remembered && !isSpecializedModelId(remembered) && models.some((m) => m.id === remembered)) {
        await settings.updateField('ai_model', remembered);
      } else if (models.length > 0) {
        await settings.updateField('ai_model', pickDefaultGenerationModel(models));
      } else {
        await settings.updateField('ai_model', '');
      }
      if (superseded()) return;
      for (const field of staleFeatureModelFields(models, settings.state)) {
        if (superseded()) return;
        await settings.updateField(field, null);
      }
    } catch (err) {
      if (!superseded() && !settings.saveError) {
        if (targetPairedCap) {
          providerSwitchError = formatError(err) || 'Could not switch office-server provider.';
        } else {
          modelsError = formatError(err);
        }
      }
    } finally {
      if (!disposed && token === modelFetchToken) {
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
    } catch {
      /* SettingsContent shows saveError. */
    }
  }

  async function adoptServerOcrDefault(modelId: string) {
    try {
      await settings.updateField('ocr_model', modelId);
    } catch {
      /* SettingsContent shows saveError. */
    }
  }

  let temperatureDraft = $derived(settings.state.temperature);

  async function handleTemperatureCommit() {
    try {
      await settings.updateField('temperature', temperatureDraft);
    } catch {
      temperatureDraft = settings.state.temperature;
    }
  }
</script>

{#snippet modelOptionsDisclosure()}
  <details class="settings-disclosure">
    <summary><span>Model options</span><span class="disclosure-hint">{modelOptionsSummary}</span></summary>
    <ModelOverrideSelect
      id="ocr-model"
      label="OCR / Vision Model"
      field="ocr_model"
      hint="Vision model for extracting text from dropped documents (e.g. glm-ocr).
        If not set, the generation model is used."
      models={ocrSelectModels}
      sentinelLabel="(use generation model)"
      unavailableWarning={savedOcrModelUnavailable
        ? `The office server no longer offers ${settings.state.ocr_model} on ${providerLabel(settings.state.ai_provider)}. Choose another OCR model or inherit the generation model.`
        : ''}
    />

    <ModelOverrideSelect
      id="translation-model"
      label="Translation Model"
      field="translation_model"
      hint="Model used by the Translate tab. Conversational translation needs far
        less model than note generation — a small (1-4 B) model here makes live
        utterance turnaround much faster. If not set, the generation model is used."
      models={translationSelectModels}
      unavailableWarning={savedTranslationModelUnavailable
        ? `The office server no longer offers ${settings.state.translation_model} on ${providerLabel(settings.state.ai_provider)}. Choose another translation model or inherit the generation model.`
        : ''}
    />
    {#if translationModelIsSpecialized}
      <Callout kind="warning">
        <p class="generation-model-warning">
          <strong>{settings.state.translation_model}</strong> is a specialized (non-chat) model — it
          cannot reliably translate clinical conversations. Choose a general chat model or select
          <em>(use generation model)</em>.
        </p>
      </Callout>
    {/if}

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
{/snippet}

{#snippet providerServersList()}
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
        credential={credentials.lmstudio}
        pairedOwned={isProviderPairedOwned('lmstudio')}
        getFetchToken={() => fetchToken}
        onEndpointChanged={handleManualEndpointChanged}
        onKeySaved={reloadAfterSave}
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
        credential={credentials.ollama}
        pairedOwned={isProviderPairedOwned('ollama')}
        getFetchToken={() => fetchToken}
        onEndpointChanged={handleManualEndpointChanged}
        onKeySaved={reloadAfterSave}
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
        credential={credentials.omlx}
        pairedOwned={isProviderPairedOwned('omlx')}
        getFetchToken={() => fetchToken}
        onEndpointChanged={handleManualEndpointChanged}
        onKeySaved={reloadAfterSave}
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
{/snippet}

{#if usesPairedServer}
  <div class="paired-card">
    <div class="form-group">
      <span class="form-label">Office server</span>
      <span class="server-status" role="status">
        {serverLabel ? `${serverLabel} · ` : ''}Connected{loading ? ' · checking…' : ''}
      </span>
      <span class="form-hint">
        Providers and models are read from the office server with your pairing — no address or key needed.
      </span>
    </div>

    {#if capabilities?.legacy_server}
      <Callout kind="info" role="status">
        This office server runs an older version of FerriScribe, so provider defaults and OCR model
        discovery are limited. Update the office server for full AI discovery.
      </Callout>
    {/if}

    <div class="form-group">
      <label for="ai-provider" class="form-label">AI Provider</label>
      <select
        id="ai-provider"
        value={settings.state.ai_provider}
        onchange={handleAiProviderChange}
        disabled={switchInFlight}
      >
        {#each PROVIDER_IDS as id (id)}
          <option value={id}>{pairedProviderOptionLabel(id)}</option>
        {/each}
      </select>
      {#each offlinePairedProviders as provider (provider.id)}
        <span class="form-hint">
          {provider.label}: Currently offline on the office server.
        </span>
      {/each}
      {#if providerSwitchError}
        <Callout kind="warning">{providerSwitchError}</Callout>
      {/if}
    </div>

    <div class="form-group">
      <label for="ai-model" class="form-label">Model</label>
      <select
        id="ai-model"
        value={settings.state.ai_model}
        onchange={handleAiModelChange}
        disabled={loading || switchInFlight}
      >
        {#if activeProviderCap && !activeProviderCap.available}
          <option value="">Provider offline on office server</option>
        {:else if pairedActiveModels.length === 0}
          <option value="">No models available</option>
        {:else}
          {#if savedGenerationModelUnavailable}
            <option value={settings.state.ai_model} disabled>
              {settings.state.ai_model} (unavailable)
            </option>
          {/if}
          {#each pairedActiveModels as model (model.id)}
            <option value={model.id}>
              {activeProviderCap?.active && capabilities?.default_model === model.id
                ? `${model.name} — Office server default`
                : model.name}
            </option>
          {/each}
        {/if}
      </select>

      {#if activeProviderCap && !activeProviderCap.available}
        <Callout kind="warning">
          <p class="model-list-error-hint">{officeServedHint(settings.state.ai_provider)}</p>
        </Callout>
      {/if}

      {#if savedGenerationModelUnavailable}
        <Callout kind="warning">
          The office server no longer offers <strong>{settings.state.ai_model}</strong> on
          {providerLabel(settings.state.ai_provider)}. Choose another model above.
        </Callout>
      {/if}

      {#if generationModelIsSpecialized}
        <Callout kind="warning">
          <p class="generation-model-warning">
            <strong>{settings.state.ai_model}</strong> is an OCR / specialized model, not a general
            chat model — it cannot reliably write clinical notes. Choose a general chat model above.
            To use it for document extraction, select it under Model options → OCR / Vision Model.
          </p>
        </Callout>
      {/if}
    </div>

    {#if savedOcrModelUnavailable}
      <Callout kind="warning">
        The office server no longer offers your saved OCR model
        <strong>{settings.state.ocr_model}</strong> on {providerLabel(settings.state.ai_provider)}.
        Open Model options to choose an available OCR model.
      </Callout>
    {/if}

    {#if savedTranslationModelUnavailable}
      <Callout kind="warning">
        The office server no longer offers your saved translation model
        <strong>{settings.state.translation_model}</strong> on {providerLabel(settings.state.ai_provider)}.
        Open Model options to choose an available translation model.
      </Callout>
    {/if}

    {#if suggestedServerOcrModel}
      <Callout kind="info" role="status">
        <div class="ocr-suggestion">
          <span>
            The office server uses <strong>{suggestedServerOcrModel}</strong> for OCR, while this
            computer currently uses
            {settings.state.ocr_model ? settings.state.ocr_model : 'the generation model'}.
          </span>
          <button
            type="button"
            class="btn-adopt-ocr"
            onclick={() => void adoptServerOcrDefault(suggestedServerOcrModel!)}
          >
            Use {suggestedServerOcrModel}
          </button>
        </div>
      </Callout>
    {/if}

    <div class="form-group actions">
      <button
        class="btn-test-connection"
        type="button"
        disabled={switchInFlight}
        onclick={() => void loadCapabilities()}
      >
        Refresh
      </button>
      <button
        class="btn-test-connection"
        type="button"
        disabled={test.status === 'testing' || switchInFlight}
        onclick={() =>
          test.run(async () => {
            statusFromProbe = true;
            return probePairedServer();
          })}
      >
        {test.status === 'testing' ? 'Testing…' : 'Test Connection'}
      </button>
      {#if test.status === 'success'}
        <span class="test-result test-success">✓ {test.message}</span>
      {:else if test.status === 'error'}
        <span class="test-result test-error">✗ {test.message}</span>
      {/if}
    </div>
  </div>
{:else if !answered}
  <div class="form-group actions">
    <span class="form-hint" role="status">Checking your office server…</span>
    <button
      class="btn-test-connection"
      type="button"
      onclick={() => void loadCapabilities()}
    >
      Refresh
    </button>
  </div>
{:else}
  {#if capabilitiesError}
    <Callout kind="danger">
      Could not read the office server's AI capabilities: {capabilitiesError}
      Enter the server manually below, or try again.
    </Callout>
    <div class="form-group">
      <button
        class="btn-test-connection"
        type="button"
        onclick={() => void loadCapabilities()}
      >
        Refresh
      </button>
    </div>
  {/if}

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
          {isEffectivelyPaired
            ? officeServedHint(settings.state.ai_provider)
            : providerStartHint(settings.state.ai_provider)}
        </p>
      </Callout>
    {/if}
  </div>
{/if}

{#if providerBusy.hasHint(settings.state.ai_provider)}
  <Callout kind="info" role="status">
    <div class="concurrency-hint">
      <span>{providerConcurrencyHint(settings.state.ai_provider, usesPairedServer)}</span>
      <button
        class="btn-test-connection"
        type="button"
        onclick={() => providerBusy.dismiss(settings.state.ai_provider)}
      >
        Dismiss
      </button>
    </div>
  </Callout>
{/if}

{@render modelOptionsDisclosure()}

{#if answered}
  {#if usesPairedServer}
    <details class="settings-disclosure" use:keepErrorsVisible>
      <summary>
        <span>Manual server configuration</span>
        <span class="disclosure-hint">Host, port, API key &amp; thinking</span>
      </summary>
      {@render providerServersList()}
    </details>
  {:else}
    <details class="settings-disclosure" use:keepErrorsVisible>
      <summary>
        <span>Server configuration</span>
        <span class="disclosure-hint">
          {providerLabel(settings.state.ai_provider)} · host, port, authentication &amp; thinking
        </span>
      </summary>
      {@render providerServersList()}
    </details>
  {/if}
{/if}

<style>
  .concurrency-hint {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 10px;
    overflow-wrap: anywhere;
  }

  .concurrency-hint > span {
    flex: 1 1 240px;
  }

  .paired-card {
    display: flex;
    flex-direction: column;
    gap: 14px;
    padding: 14px;
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    background-color: var(--bg-card);
  }

  .form-group {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }

  .form-group.actions {
    flex-direction: row;
    align-items: center;
    flex-wrap: wrap;
    gap: 10px;
  }

  .form-label {
    font-size: 13px;
    font-weight: 500;
    color: var(--text-secondary);
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .server-status {
    font-size: 13px;
    font-weight: 600;
    color: var(--text-primary);
  }

  .form-hint {
    font-size: 11px;
    color: var(--text-secondary);
  }

  .ocr-suggestion {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
  }

  .btn-adopt-ocr {
    flex-shrink: 0;
    padding: 5px 12px;
    font-size: 12px;
    font-weight: 500;
    color: var(--text-inverse);
    background-color: var(--accent-solid);
    border: 1px solid transparent;
    border-radius: var(--radius-sm);
    cursor: pointer;
    transition: background-color 0.15s ease;
  }

  .btn-adopt-ocr:hover {
    background-color: var(--accent-solid-hover);
  }

  .btn-test-connection {
    align-self: flex-start;
    padding: 6px 14px;
    font-size: 13px;
    font-weight: 500;
    color: var(--text-secondary);
    background-color: var(--bg-tertiary);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    cursor: pointer;
    transition: background-color 0.15s ease, color 0.15s ease, border-color 0.15s ease;
  }

  .btn-test-connection:hover:not(:disabled) {
    background-color: var(--bg-hover);
    color: var(--text-primary);
    border-color: var(--accent);
  }

  .btn-test-connection:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }

  .test-result {
    font-size: 13px;
  }

  .test-success {
    color: var(--success-text);
  }

  .test-error {
    color: var(--danger-text);
  }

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
    background-color: var(--bg-tertiary);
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
