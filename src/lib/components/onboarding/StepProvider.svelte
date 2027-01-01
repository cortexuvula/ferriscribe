<script lang="ts">
  import { onMount, onDestroy } from 'svelte';
  import { invoke } from '@tauri-apps/api/core';
  import { settings } from '../../stores/settings.svelte';
  import { remoteAi } from '../../stores/remoteAi.svelte';
  import {
    getApiKey,
    setApiKey,
    testLmStudioConnection,
    testOllamaConnection,
    testOmlxConnection,
  } from '../../api/settings';
  import { listModels, reinitProviders, type ModelInfo } from '../../api/chat';
  import { pairedConnection, type PairedConnectionInfo } from '../../api/sharing';
  import { useTestConnection } from '../../composables/useTestConnection.svelte';
  import {
    isSpecializedModelId,
    pickDefaultGenerationModel,
    staleFeatureModelFields,
  } from '../../utils/modelOverrides';
  import { classifyEndpoint, isLocalOrAllowed } from '../../utils/endpointPolicy';
  import { formatError } from '../../types/errors';
  import type { AppConfig } from '../../types';

  interface Props {
    onNext: () => void;
    onBack: () => void;
    onSkip: () => void;
  }
  const { onNext, onBack, onSkip }: Props = $props();

  type LocalProvider = 'lmstudio' | 'ollama' | 'omlx';
  type ApiKeySlot = 'lmstudio_api_key' | 'ollama_api_key' | 'omlx_api_key';
  const PROVIDERS: readonly {
    id: LocalProvider;
    label: string;
    defaultPort: number;
    apiKeySlot: ApiKeySlot;
  }[] = [
    { id: 'lmstudio', label: 'LM Studio', defaultPort: 1234, apiKeySlot: 'lmstudio_api_key' },
    { id: 'ollama', label: 'Ollama', defaultPort: 11434, apiKeySlot: 'ollama_api_key' },
    { id: 'omlx', label: 'oMLX', defaultPort: 8000, apiKeySlot: 'omlx_api_key' },
  ];

  function apiKeySlotFor(p: LocalProvider): ApiKeySlot {
    if (p === 'lmstudio') return 'lmstudio_api_key';
    if (p === 'omlx') return 'omlx_api_key';
    return 'ollama_api_key';
  }

  const OCR_VLM_TOKENS = ['ocr', 'vl', 'vlm', 'vision', 'llava', 'pixtral', 'internvl', 'minicpm'];

  function normalizeProvider(raw: string): LocalProvider {
    if (raw === 'ollama' || raw === 'omlx') return raw;
    return 'lmstudio';
  }

  function isDedicatedOcrModelId(id: string): boolean {
    return id.split(/[^0-9A-Za-z]+/).some((t) => t.toLowerCase() === 'ocr');
  }

  function isOcrOrVlmModelId(id: string): boolean {
    return id.split(/[^0-9A-Za-z]+/).some((t) => OCR_VLM_TOKENS.includes(t.toLowerCase()));
  }

  function isValidPort(port: number): boolean {
    return Number.isInteger(port) && port >= 1 && port <= 65535;
  }

  // Local copies seeded from settings so the user can edit before saving.
  let provider = $state<LocalProvider>(normalizeProvider(settings.state.ai_provider));
  let lmHost = $state(settings.state.lmstudio_host || 'localhost');
  let lmPort = $state(settings.state.lmstudio_port || 1234);
  let ollamaHost = $state(settings.state.ollama_host || 'localhost');
  let ollamaPort = $state(settings.state.ollama_port || 11434);
  let omlxHost = $state(settings.state.omlx_host || 'localhost');
  let omlxPort = $state(settings.state.omlx_port || 8000);

  let apiKeys = $state<Record<LocalProvider, string>>({ lmstudio: '', ollama: '', omlx: '' });
  let apiKeyDirty = $state<Record<LocalProvider, boolean>>({
    lmstudio: false,
    ollama: false,
    omlx: false,
  });

  const test = useTestConnection();

  let pairedConn = $state<PairedConnectionInfo | null>(null);
  let unpairing = $state(false);
  let probing = $state(false);
  let probeResults = $state<Record<LocalProvider, { ok: boolean; message: string } | null>>({
    lmstudio: null,
    ollama: null,
    omlx: null,
  });
  let userPickedProvider = false;

  let models = $state<ModelInfo[]>([]);
  let modelsLoaded = $state(false);
  let loadingModels = $state(false);
  let selectedAiModel = $state(settings.state.ai_model || '');
  let selectedOcrModel = $state(settings.state.ocr_model ?? '');

  let saving = $state(false);
  let saveError = $state<string | null>(null);
  let disposed = false;
  let keysSeq = 0;
  let probeSeq = 0;
  let modelsSeq = 0;

  const activeHost = $derived(
    provider === 'lmstudio' ? lmHost : provider === 'omlx' ? omlxHost : ollamaHost,
  );
  const activePort = $derived(
    provider === 'lmstudio' ? lmPort : provider === 'omlx' ? omlxPort : ollamaPort,
  );
  const endpointOk = $derived(
    isLocalOrAllowed(activeHost.trim(), settings.state.allow_public_endpoint),
  );
  const endpointKind = $derived(classifyEndpoint(activeHost.trim()));

  const clinicalModels = $derived(models.filter((m) => !isSpecializedModelId(m.id)));
  const ocrModels = $derived(models.filter((m) => isOcrOrVlmModelId(m.id)));
  const detectedList = $derived(
    PROVIDERS.filter((p) => probeResults[p.id]?.ok === true),
  );

  function testFnFor(
    p: LocalProvider,
  ): (host: string, port: number, apiKey?: string | null) => Promise<string> {
    if (p === 'lmstudio') return testLmStudioConnection;
    if (p === 'omlx') return testOmlxConnection;
    return testOllamaConnection;
  }

  function hostFor(p: LocalProvider): string {
    if (p === 'lmstudio') return lmHost.trim() || 'localhost';
    if (p === 'omlx') return omlxHost.trim() || 'localhost';
    return ollamaHost.trim() || 'localhost';
  }

  function portFor(p: LocalProvider): number {
    if (p === 'lmstudio') return Number(lmPort);
    if (p === 'omlx') return Number(omlxPort);
    return Number(ollamaPort);
  }

  function endpointConfigPatch(p: LocalProvider): Partial<AppConfig> {
    if (p === 'lmstudio') {
      return {
        ai_provider: 'lmstudio',
        lmstudio_host: hostFor('lmstudio'),
        lmstudio_port: isValidPort(portFor('lmstudio')) ? portFor('lmstudio') : 1234,
      };
    }
    if (p === 'omlx') {
      return {
        ai_provider: 'omlx',
        omlx_host: hostFor('omlx'),
        omlx_port: isValidPort(portFor('omlx')) ? portFor('omlx') : 8000,
      };
    }
    return {
      ai_provider: 'ollama',
      ollama_host: hostFor('ollama'),
      ollama_port: isValidPort(portFor('ollama')) ? portFor('ollama') : 11434,
    };
  }

  function endpointMatchesSaved(p: LocalProvider): boolean {
    if (apiKeyDirty[p]) return false;
    if (p === 'lmstudio') {
      return (
        hostFor('lmstudio') === (settings.state.lmstudio_host || 'localhost') &&
        portFor('lmstudio') === settings.state.lmstudio_port
      );
    }
    if (p === 'omlx') {
      return (
        hostFor('omlx') === (settings.state.omlx_host || 'localhost') &&
        portFor('omlx') === settings.state.omlx_port
      );
    }
    return (
      hostFor('ollama') === (settings.state.ollama_host || 'localhost') &&
      portFor('ollama') === settings.state.ollama_port
    );
  }

  function applyModelsList(fetched: ModelInfo[]) {
    models = fetched;
    modelsLoaded = true;
    if (fetched.length === 0) {
      selectedAiModel = '';
      selectedOcrModel = '';
      return;
    }
    if (!selectedAiModel || !fetched.some((m) => m.id === selectedAiModel)) {
      selectedAiModel = pickDefaultGenerationModel(fetched);
    }
    if (selectedOcrModel && !fetched.some((m) => m.id === selectedOcrModel)) {
      selectedOcrModel = '';
    }
    if (!selectedOcrModel) {
      const dedicatedOcr = fetched.find((m) => isDedicatedOcrModelId(m.id));
      if (dedicatedOcr) {
        selectedOcrModel = dedicatedOcr.id;
      }
    }
  }

  async function fetchModelsFor(p: LocalProvider) {
    const seq = ++modelsSeq;
    loadingModels = true;
    try {
      const fetched = await listModels(p);
      if (disposed || seq !== modelsSeq || p !== provider) return;
      applyModelsList(fetched);
    } catch {
      if (disposed || seq !== modelsSeq) return;
      models = [];
      modelsLoaded = false;
    } finally {
      if (!disposed && seq === modelsSeq) {
        loadingModels = false;
      }
    }
  }

  async function loadStoredKeys() {
    const seq = ++keysSeq;
    await Promise.allSettled(
      PROVIDERS.map(async ({ id, apiKeySlot }) => {
        try {
          const key = await getApiKey(apiKeySlot);
          if (!disposed && seq === keysSeq && key && !apiKeyDirty[id]) {
            apiKeys = { ...apiKeys, [id]: key };
          }
        } catch {
          // Keychain unavailable or empty — leave blank.
        }
      }),
    );
  }

  async function probeLocalProviders(allowAutoSelect: boolean) {
    const seq = ++probeSeq;
    probing = true;
    const results: Record<LocalProvider, { ok: boolean; message: string } | null> = {
      lmstudio: null,
      ollama: null,
      omlx: null,
    };

    await Promise.allSettled(
      PROVIDERS.map(async ({ id, defaultPort }) => {
        const key = apiKeys[id] || null;
        try {
          const msg = await testFnFor(id)('localhost', defaultPort, key);
          results[id] = { ok: true, message: msg || 'Connected' };
        } catch (e) {
          results[id] = { ok: false, message: formatError(e) };
        }
      }),
    );

    if (disposed || seq !== probeSeq) return;
    probeResults = results;
    probing = false;

    if (allowAutoSelect && !userPickedProvider) {
      const currentReachable = results[provider]?.ok === true;
      const firstReachable = PROVIDERS.find((p) => results[p.id]?.ok === true);
      if (!currentReachable && firstReachable) {
        provider = firstReachable.id;
      }
    }

    if (results[provider]?.ok === true && endpointMatchesSaved(provider)) {
      await fetchModelsFor(provider);
    }
  }

  function selectProvider(next: LocalProvider) {
    userPickedProvider = true;
    if (next === provider) return;
    provider = next;
    ++modelsSeq;
    loadingModels = false;
    saveError = null;
    test.reset();
    models = [];
    modelsLoaded = false;
    selectedAiModel = '';
    selectedOcrModel = '';
    if (probeResults[next]?.ok === true && endpointMatchesSaved(next)) {
      void fetchModelsFor(next);
    }
  }

  function onEndpointFieldEdit() {
    userPickedProvider = true;
    saveError = null;
    test.reset();
    models = [];
    modelsLoaded = false;
  }

  function validateActiveEndpoint(): string | null {
    const host = activeHost.trim();
    const port = Number(activePort);
    if (!host) {
      return 'Please enter a host name or IP address.';
    }
    if (!isValidPort(port)) {
      return 'Port must be a whole number between 1 and 65535.';
    }
    if (!isLocalOrAllowed(host, settings.state.allow_public_endpoint)) {
      return `Host "${host}" is a public-internet address (${classifyEndpoint(host)}). Use a local or LAN/Tailscale server to keep patient data private.`;
    }
    return null;
  }

  async function runTest() {
    saveError = null;
    const validationErr = validateActiveEndpoint();
    if (validationErr) {
      saveError = validationErr;
      return;
    }
    const targetProvider = provider;
    const host = hostFor(targetProvider);
    const port = portFor(targetProvider);
    let key: string | null = apiKeys[targetProvider] || null;
    if (!key && !apiKeyDirty[targetProvider]) {
      try {
        key = await getApiKey(apiKeySlotFor(targetProvider));
      } catch {
        key = null;
      }
    }
    if (disposed || targetProvider !== provider) return;

    const won = await test.run(async () => {
      const msg = await testFnFor(targetProvider)(host, port, key);
      return msg || 'Connected';
    });

    if (disposed || !won || test.status !== 'success' || targetProvider !== provider) return;

    // Fetch models so the clinician can inspect/pick clinical + OCR models now.
    // If host/port/key changed from what AppState currently holds, persist &
    // reinit BEFORE listing so we never query a stale endpoint.
    if (!endpointMatchesSaved(targetProvider)) {
      try {
        if (apiKeyDirty[targetProvider]) {
          const keyToSave = apiKeys[targetProvider];
          await setApiKey(apiKeySlotFor(targetProvider), keyToSave);
          if (!disposed && apiKeys[targetProvider] === keyToSave) {
            apiKeyDirty = { ...apiKeyDirty, [targetProvider]: false };
          }
        }
        if (disposed || targetProvider !== provider) return;
        await settings.save({
          ...settings.state,
          ...endpointConfigPatch(targetProvider),
        });
        await reinitProviders();
      } catch {
        return;
      }
    }
    if (disposed || targetProvider !== provider) return;
    await fetchModelsFor(targetProvider);
  }

  async function handleUnpairAndUseLocal() {
    if (unpairing) return;
    unpairing = true;
    saveError = null;
    try {
      await invoke('unpair');
      await settings.load();
      remoteAi.reset();
      if (disposed) return;
      pairedConn = null;
      provider = normalizeProvider(settings.state.ai_provider);
      lmHost = settings.state.lmstudio_host || 'localhost';
      lmPort = settings.state.lmstudio_port || 1234;
      ollamaHost = settings.state.ollama_host || 'localhost';
      ollamaPort = settings.state.ollama_port || 11434;
      omlxHost = settings.state.omlx_host || 'localhost';
      omlxPort = settings.state.omlx_port || 8000;
      selectedAiModel = settings.state.ai_model || '';
      selectedOcrModel = settings.state.ocr_model ?? '';
      apiKeys = { lmstudio: '', ollama: '', omlx: '' };
      apiKeyDirty = { lmstudio: false, ollama: false, omlx: false };
      test.reset();
      await loadStoredKeys();
      if (disposed) return;
      await probeLocalProviders(true);
    } catch (e) {
      if (!disposed) {
        saveError = `Failed to unpair: ${formatError(e)}`;
      }
    } finally {
      if (!disposed) unpairing = false;
    }
  }

  async function saveAndNext() {
    if (saving || unpairing) return;
    const validationErr = validateActiveEndpoint();
    if (validationErr) {
      saveError = validationErr;
      return;
    }
    saving = true;
    saveError = null;
    const targetProvider = provider;
    try {
      if (apiKeyDirty[targetProvider]) {
        const keyToSave = apiKeys[targetProvider];
        await setApiKey(apiKeySlotFor(targetProvider), keyToSave);
        if (!disposed && apiKeys[targetProvider] === keyToSave) {
          apiKeyDirty = { ...apiKeyDirty, [targetProvider]: false };
        }
      }

      const initialConfig: AppConfig = {
        ...settings.state,
        ...endpointConfigPatch(targetProvider),
        ...(selectedAiModel ? { ai_model: selectedAiModel } : {}),
        ocr_model: selectedOcrModel || null,
      };
      await settings.save(initialConfig);

      // Reinitialize live providers BEFORE listing models so listModels()
      // queries the newly-saved host/port/key instead of stale endpoints.
      await reinitProviders();

      try {
        const fetched = await listModels(targetProvider);
        if (!disposed && fetched.length > 0) {
          const patch: Partial<AppConfig> = {};
          const chosenAi =
            selectedAiModel && fetched.some((m) => m.id === selectedAiModel)
              ? selectedAiModel
              : pickDefaultGenerationModel(fetched);
          if (chosenAi && chosenAi !== settings.state.ai_model) {
            patch.ai_model = chosenAi;
          }
          for (const field of staleFeatureModelFields(fetched, settings.state)) {
            patch[field] = null;
          }
          if (!selectedOcrModel && settings.state.ocr_model === null) {
            const dedicatedOcr = fetched.find((m) => isDedicatedOcrModelId(m.id));
            if (dedicatedOcr) {
              patch.ocr_model = dedicatedOcr.id;
            }
          }
          if (Object.keys(patch).length > 0) {
            await settings.save({ ...settings.state, ...patch });
          }
        }
      } catch (e) {
        console.error('Could not check models after provider save:', e);
      }

      if (!disposed) {
        onNext();
      }
    } catch (e) {
      if (!disposed) {
        saveError = formatError(e);
      }
    } finally {
      if (!disposed) {
        saving = false;
      }
    }
  }

  onMount(async () => {
    try {
      pairedConn = await pairedConnection();
    } catch {
      pairedConn = null;
    }
    if (disposed) return;
    await loadStoredKeys();
    if (disposed) return;
    if (!pairedConn) {
      await probeLocalProviders(true);
    }
  });

  onDestroy(() => {
    disposed = true;
  });
</script>

<h2>Set up your AI provider</h2>
<p class="hint">
  FerriScribe uses a local AI server (Ollama, LM Studio, or oMLX) to generate clinical notes.
  Pick the one you have installed, test the connection, and choose your clinical model.
</p>

{#if pairedConn}
  <div class="callout warning" role="alert">
    <p>
      <strong>This computer is currently paired with an Office Server</strong>
      ({pairedConn.lan ?? pairedConn.tailscale ?? pairedConn.label}). Unpair first to configure a
      local AI server without leaving stale remote endpoints behind.
    </p>
    <button
      type="button"
      class="btn-warning"
      disabled={unpairing || saving}
      onclick={handleUnpairAndUseLocal}
    >
      {unpairing ? 'Unpairing…' : 'Unpair & use local'}
    </button>
  </div>
{/if}

<div class="detect-bar">
  <div class="detect-info">
    {#if probing}
      <span class="detect-status">Checking localhost for running AI servers…</span>
    {:else if detectedList.length > 0}
      <span class="detect-status">Detected locally:</span>
      <div class="detect-chips">
        {#each detectedList as item (item.id)}
          <button
            type="button"
            class="detect-chip"
            class:active={provider === item.id}
            onclick={() => selectProvider(item.id)}
          >
            ✓ {item.label}
          </button>
        {/each}
      </div>
    {:else}
      <span class="detect-status">No local AI servers detected on default ports yet.</span>
    {/if}
  </div>
  <button
    type="button"
    class="btn-secondary small"
    disabled={probing || saving || unpairing}
    onclick={() => void probeLocalProviders(false)}
  >
    {probing ? 'Checking…' : 'Refresh'}
  </button>
</div>

<div class="field">
  <label for="ob-provider">Provider</label>
  <select
    id="ob-provider"
    value={provider}
    disabled={saving || unpairing}
    onchange={(e) => selectProvider(normalizeProvider((e.currentTarget as HTMLSelectElement).value))}
  >
    <option value="lmstudio">LM Studio</option>
    <option value="ollama">Ollama</option>
    <option value="omlx">oMLX</option>
  </select>
</div>

{#if provider === 'lmstudio'}
  <div class="row">
    <div class="field grow">
      <label for="ob-lm-host">Host</label>
      <input
        id="ob-lm-host"
        type="text"
        bind:value={lmHost}
        oninput={onEndpointFieldEdit}
        placeholder="localhost"
        disabled={saving || unpairing}
      />
    </div>
    <div class="field port-field">
      <label for="ob-lm-port">Port</label>
      <input
        id="ob-lm-port"
        type="number"
        min="1"
        max="65535"
        bind:value={lmPort}
        oninput={onEndpointFieldEdit}
        placeholder="1234"
        disabled={saving || unpairing}
      />
    </div>
  </div>
{:else if provider === 'omlx'}
  <div class="row">
    <div class="field grow">
      <label for="ob-omlx-host">Host</label>
      <input
        id="ob-omlx-host"
        type="text"
        bind:value={omlxHost}
        oninput={onEndpointFieldEdit}
        placeholder="localhost"
        disabled={saving || unpairing}
      />
    </div>
    <div class="field port-field">
      <label for="ob-omlx-port">Port</label>
      <input
        id="ob-omlx-port"
        type="number"
        min="1"
        max="65535"
        bind:value={omlxPort}
        oninput={onEndpointFieldEdit}
        placeholder="8000"
        disabled={saving || unpairing}
      />
    </div>
  </div>
{:else}
  <div class="row">
    <div class="field grow">
      <label for="ob-ollama-host">Host</label>
      <input
        id="ob-ollama-host"
        type="text"
        bind:value={ollamaHost}
        oninput={onEndpointFieldEdit}
        placeholder="localhost"
        disabled={saving || unpairing}
      />
    </div>
    <div class="field port-field">
      <label for="ob-ollama-port">Port</label>
      <input
        id="ob-ollama-port"
        type="number"
        min="1"
        max="65535"
        bind:value={ollamaPort}
        oninput={onEndpointFieldEdit}
        placeholder="11434"
        disabled={saving || unpairing}
      />
    </div>
  </div>
{/if}

{#if !endpointOk}
  <div class="callout warning" role="alert">
    Public-internet host detected ({endpointKind}). Use a localhost, LAN, or Tailscale server so
    patient data never leaves your clinic network.
  </div>
{/if}

<div class="field">
  <label for="ob-api-key">API key (optional)</label>
  <input
    id="ob-api-key"
    type="password"
    autocomplete="off"
    value={apiKeys[provider]}
    placeholder="Leave blank if your local server doesn't require auth"
    disabled={saving || unpairing}
    oninput={(e) => {
      apiKeys = { ...apiKeys, [provider]: (e.currentTarget as HTMLInputElement).value };
      apiKeyDirty = { ...apiKeyDirty, [provider]: true };
      onEndpointFieldEdit();
    }}
  />
</div>

<div class="test-row">
  <button
    type="button"
    class="btn-secondary"
    onclick={runTest}
    disabled={test.status === 'testing' || saving || unpairing}
  >
    {test.status === 'testing' ? 'Testing…' : 'Test connection'}
  </button>
  {#if test.status === 'success'}
    <span class="test-ok" role="status">✓ {test.message}</span>
  {:else if test.status === 'error'}
    <span class="test-fail" title={test.message}>✗ Not reachable</span>
  {/if}
</div>
{#if test.status === 'error' && test.message}
  <p class="error-detail" role="alert">{test.message}</p>
{/if}

{#if loadingModels}
  <p class="hint" role="status">Loading available models…</p>
{:else if modelsLoaded}
  {#if models.length === 0}
    <div class="callout warning" role="alert">
      Connected, but 0 models are installed on this server. Download or load a clinical language
      model in {PROVIDERS.find((p) => p.id === provider)?.label} before generating notes.
    </div>
  {:else}
    {#if clinicalModels.length === 0}
      <div class="callout warning" role="alert">
        Only specialized models (such as OCR or embeddings) were found — no general clinical
        language model is loaded yet. Install a chat/instruction model for note generation.
      </div>
    {/if}

    <div class="field">
      <label for="ob-ai-model">Clinical AI model</label>
      <select id="ob-ai-model" bind:value={selectedAiModel} disabled={saving || unpairing}>
        {#each models as m (m.id)}
          <option value={m.id}>
            {m.name || m.id}{isSpecializedModelId(m.id) ? ' (specialized)' : ''}
          </option>
        {/each}
      </select>
    </div>

    {#if ocrModels.length > 0}
      <div class="field">
        <label for="ob-ocr-model">OCR / document model (optional)</label>
        <select id="ob-ocr-model" bind:value={selectedOcrModel} disabled={saving || unpairing}>
          <option value="">Use clinical AI model (default)</option>
          {#each ocrModels as m (m.id)}
            <option value={m.id}>{m.name || m.id}</option>
          {/each}
        </select>
      </div>
    {/if}
  {/if}
{/if}

{#if saveError}
  <p class="error-detail" role="alert">{saveError}</p>
{/if}

<div class="actions">
  <button type="button" class="btn-secondary" onclick={onBack} disabled={saving || unpairing}>
    ← Back
  </button>
  <div class="actions-right">
    <button type="button" class="btn-skip" onclick={onSkip} disabled={saving || unpairing}>
      Skip for now
    </button>
    <button
      type="button"
      class="btn-primary"
      onclick={saveAndNext}
      disabled={saving || unpairing}
    >
      {saving ? 'Saving…' : 'Next →'}
    </button>
  </div>
</div>

<style>
  h2 {
    font-size: 18px;
    font-weight: 600;
    margin: 0 0 4px;
    color: var(--text-primary);
  }
  .hint {
    font-size: 13px;
    color: var(--text-secondary);
    margin: 0 0 14px;
    line-height: 1.5;
  }
  .detect-bar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    padding: 8px 10px;
    margin-bottom: 14px;
    background-color: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    flex-wrap: wrap;
  }
  .detect-info {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }
  .detect-status {
    font-size: 12px;
    color: var(--text-secondary);
  }
  .detect-chips {
    display: flex;
    gap: 6px;
    flex-wrap: wrap;
  }
  .detect-chip {
    padding: 3px 9px;
    font-size: 12px;
    font-weight: 500;
    color: var(--success-text);
    background-color: var(--success-bg);
    border: 1px solid color-mix(in srgb, var(--success) 45%, var(--border));
    border-radius: var(--radius-sm);
    cursor: pointer;
    transition: border-color 0.15s ease, box-shadow 0.15s ease;
  }
  .detect-chip:hover {
    border-color: var(--accent);
  }
  .detect-chip.active {
    border-color: var(--accent);
    box-shadow: 0 0 0 1px var(--accent);
  }
  .callout {
    padding: 10px 12px;
    border-radius: var(--radius-md);
    font-size: 12px;
    line-height: 1.45;
    margin-bottom: 12px;
  }
  .callout.warning {
    background-color: var(--warning-bg);
    color: var(--warning-text);
    border: 1px solid color-mix(in srgb, var(--warning) 45%, var(--border));
  }
  .callout p {
    margin: 0 0 8px;
  }
  .btn-warning {
    padding: 6px 12px;
    font-size: 12px;
    font-weight: 600;
    color: var(--text-inverse);
    background-color: var(--warning-solid);
    border: none;
    border-radius: var(--radius-sm);
    cursor: pointer;
  }
  .btn-warning:hover:not(:disabled) {
    background-color: var(--warning-solid-hover);
  }
  .btn-warning:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }
  .field {
    display: flex;
    flex-direction: column;
    gap: 4px;
    margin-bottom: 12px;
  }
  .field.grow {
    flex: 1;
  }
  .port-field {
    width: 110px;
  }
  .row {
    display: flex;
    gap: 10px;
  }
  label {
    font-size: 11px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--text-secondary);
  }
  input,
  select {
    height: 32px;
    padding: 0 10px;
    font-size: 13px;
    color: var(--text-primary);
    background-color: var(--bg-input);
    border: 1px solid var(--border-input);
    border-radius: var(--radius-sm);
    box-sizing: border-box;
  }
  select {
    padding-right: 28px;
  }
  input:focus,
  select:focus {
    border-color: var(--border-focus);
  }
  .test-row {
    display: flex;
    align-items: center;
    gap: 10px;
    margin-bottom: 10px;
    flex-wrap: wrap;
  }
  .test-ok {
    font-size: 13px;
    color: var(--success-text);
    font-weight: 500;
  }
  .test-fail {
    font-size: 13px;
    color: var(--danger-text);
    font-weight: 500;
  }
  .error-detail {
    font-size: 12px;
    color: var(--danger-text);
    margin: 0 0 10px;
  }
  .actions {
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: 10px;
    margin-top: 16px;
    flex-wrap: wrap;
  }
  .actions-right {
    display: flex;
    align-items: center;
    gap: 10px;
  }
  .btn-secondary {
    padding: 8px 16px;
    font-size: 13px;
    font-weight: 500;
    color: var(--text-primary);
    background-color: transparent;
    border: 1px solid var(--border-input);
    border-radius: var(--radius-sm);
    cursor: pointer;
  }
  .btn-secondary.small {
    padding: 4px 10px;
    font-size: 12px;
  }
  .btn-secondary:hover:not(:disabled) {
    border-color: var(--accent);
    background-color: var(--bg-hover);
  }
  .btn-secondary:disabled {
    opacity: 0.6;
    cursor: not-allowed;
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
  .btn-primary:hover:not(:disabled) {
    background-color: var(--accent-solid-hover);
  }
  .btn-primary:disabled {
    opacity: 0.6;
    cursor: not-allowed;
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
  .btn-skip:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }
</style>
