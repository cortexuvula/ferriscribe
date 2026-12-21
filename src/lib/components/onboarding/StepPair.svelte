<script lang="ts">
  import { onMount, onDestroy } from 'svelte';
  import { invoke } from '@tauri-apps/api/core';
  import {
    usePairing,
    friendlyName,
    type PairedConnection,
  } from '../../composables/usePairing.svelte';
  import {
    getRemoteAiCapabilities,
    getRemoteSttCapabilities,
    pairedConnection,
    type RemoteAiCapabilities,
    type RemoteSttCapabilities,
  } from '../../api/sharing';
  import { settings } from '../../stores/settings.svelte';
  import { remoteAi } from '../../stores/remoteAi.svelte';
  import { remoteStt } from '../../stores/remoteStt.svelte';
  import { cohereSupportsLanguage } from '../../types';
  import { formatError } from '../../types/errors';

  interface Props {
    onNext: () => void;
    onBack: () => void;
    onSkip: () => void;
  }
  const { onNext, onBack, onSkip }: Props = $props();

  let pairedConn = $state<PairedConnection | null>(null);
  let aiCaps = $state<RemoteAiCapabilities | null>(null);
  let sttCaps = $state<RemoteSttCapabilities | null>(null);
  let loadingSummary = $state(false);
  let unpairing = $state(false);
  let unpairError = $state<string | null>(null);
  let disposed = false;

  function providerDisplayName(id: string | null | undefined): string {
    if (id === 'lmstudio') return 'LM Studio';
    if (id === 'ollama') return 'Ollama';
    if (id === 'omlx') return 'oMLX';
    return id || 'None';
  }

  function sttEngineDisplayName(caps: RemoteSttCapabilities | null): string {
    if (!caps) return 'Remote (pending check)';
    const active = caps.engines.find((e) => e.active || e.id === caps.active_engine);
    if (active?.label) return active.label;
    if (caps.active_engine === 'cohere') return 'Cohere Transcribe';
    if (caps.active_engine === 'whisper') return 'Whisper';
    return caps.active_engine || 'Whisper';
  }

  const effectiveSttEngine = $derived.by<'' | 'whisper' | 'cohere'>(() => {
    if (!sttCaps) return '';
    if (sttCaps.active_engine === 'cohere') return 'cohere';
    if (sttCaps.active_engine === 'whisper') return 'whisper';
    const active = sttCaps.engines.find((e) => e.active);
    return active?.id ?? '';
  });

  const onlineAiProviders = $derived(
    aiCaps ? aiCaps.providers.filter((p) => p.running || p.available) : [],
  );

  const noAiProvidersOnline = $derived(
    aiCaps !== null &&
      onlineAiProviders.length === 0 &&
      !aiCaps.active_provider,
  );

  const cohereLanguageConflict = $derived(
    effectiveSttEngine === 'cohere' && !cohereSupportsLanguage(settings.state.language),
  );

  const activeAiProviderLabel = $derived(
    providerDisplayName(aiCaps?.active_provider || settings.state.ai_provider),
  );

  const activeClinicalModel = $derived(
    settings.state.ai_model || aiCaps?.default_model || '',
  );

  const activeOcrModel = $derived(
    settings.state.ocr_model || aiCaps?.ocr?.default_model || '',
  );

  async function loadPostPairSummary() {
    loadingSummary = true;
    try {
      const [connRes, , aiRes, sttRes] = await Promise.allSettled([
        pairedConnection(),
        remoteAi.refresh(),
        getRemoteAiCapabilities(),
        getRemoteSttCapabilities(),
      ]);
      if (disposed) return;

      pairedConn = connRes.status === 'fulfilled' ? connRes.value : pairedConn;
      aiCaps = aiRes.status === 'fulfilled' ? aiRes.value : null;
      sttCaps = sttRes.status === 'fulfilled' ? sttRes.value : null;

      if (sttCaps?.uses_paired_server) {
        const engine = sttCaps.active_engine;
        remoteStt.effectiveEngine =
          engine === 'cohere' ? 'cohere' : engine === 'whisper' ? 'whisper' : '';
      }
    } finally {
      if (!disposed) {
        loadingSummary = false;
      }
    }
  }

  const pairing = usePairing(loadPostPairSummary);

  async function handleUnpairAndSwitch() {
    if (unpairing || pairing.busy) return;
    unpairing = true;
    unpairError = null;
    try {
      await invoke('unpair');
      await settings.load();
      remoteAi.reset();
      remoteStt.effectiveEngine = '';
      if (disposed) return;
      pairedConn = null;
      aiCaps = null;
      sttCaps = null;
      await pairing.prefillLabel();
      if (!disposed) {
        void pairing.rescan();
      }
    } catch (e) {
      if (!disposed) {
        unpairError = formatError(e);
      }
    } finally {
      if (!disposed) {
        unpairing = false;
      }
    }
  }

  function onPairUrlEvent(e: Event) {
    if (pairedConn || pairing.busy) return;
    const detail = (e as CustomEvent<string>).detail;
    if (typeof detail === 'string' && detail.trim().startsWith('ferriscribe://pair?')) {
      pairing.pasteUrl = detail.trim();
      void pairing.pairFromUrl();
    }
  }

  onMount(async () => {
    window.addEventListener('ferriscribe-pair-url', onPairUrlEvent);
    try {
      const existing = await pairedConnection();
      if (disposed) return;
      if (existing) {
        pairedConn = existing;
        await loadPostPairSummary();
        return;
      }
    } catch {
      // Fall through to discovery when paired_endpoint fails.
    }
    if (disposed) return;
    await pairing.prefillLabel();
    if (!disposed) {
      void pairing.rescan();
    }
  });

  onDestroy(() => {
    disposed = true;
    window.removeEventListener('ferriscribe-pair-url', onPairUrlEvent);
    pairing.dispose();
  });
</script>

<h2>Connect to your office server</h2>

{#if pairedConn}
  <p class="hint">
    This computer is paired with your clinic's Office Server. Review the capabilities detected
    below, then continue.
  </p>

  <div class="summary-card">
    <div class="summary-header">
      <span class="status-badge" aria-hidden="true">✓</span>
      <div>
        <strong>{aiCaps?.server_label || pairedConn.label || 'Office Server'}</strong>
        <div class="summary-address">
          <code>{pairedConn.lan ?? pairedConn.tailscale ?? 'Connected'}</code>
        </div>
      </div>
    </div>

    {#if loadingSummary}
      <p class="hint" role="status">Checking server AI and transcription capabilities…</p>
    {:else}
      <dl class="summary-grid">
        <dt>AI provider</dt>
        <dd>{activeAiProviderLabel}</dd>

        <dt>Clinical model</dt>
        <dd>{activeClinicalModel || 'Not selected yet'}</dd>

        <dt>OCR model</dt>
        <dd>{activeOcrModel || 'Same as clinical model'}</dd>

        <dt>Transcription engine</dt>
        <dd>{sttEngineDisplayName(sttCaps)}</dd>
      </dl>

      {#if noAiProvidersOnline}
        <div class="callout warning" role="alert">
          No AI providers are currently running on the office server. Start Ollama, LM Studio, or
          oMLX on the server before generating clinical notes.
        </div>
      {/if}

      {#if cohereLanguageConflict}
        <div class="callout warning" role="alert">
          The office server uses Cohere Transcribe, which does not support your selected
          transcription language (Auto-detect and Hindi are unavailable). Go Back to Language or
          change it later in Settings → Audio.
        </div>
      {/if}
    {/if}

    <div class="summary-footer">
      <button
        type="button"
        class="btn-danger-outline"
        disabled={unpairing || loadingSummary}
        onclick={handleUnpairAndSwitch}
      >
        {unpairing ? 'Unpairing…' : 'Unpair & switch'}
      </button>
    </div>
    {#if unpairError}
      <p class="error-detail" role="alert">{unpairError}</p>
    {/if}
  </div>

  <div class="actions">
    <button type="button" class="btn-secondary" onclick={onBack} disabled={unpairing}>
      ← Back
    </button>
    <button
      type="button"
      class="btn-primary"
      onclick={onNext}
      disabled={loadingSummary || unpairing}
    >
      Continue →
    </button>
  </div>
{:else}
  <p class="hint">
    An office server is another computer running FerriScribe that hosts the AI and transcription.
    Pick yours from the list, scan its QR code, or paste a pairing URL.
  </p>

  <div class="field">
    <label for="ob-pair-label">This computer's label</label>
    <input
      id="ob-pair-label"
      type="text"
      bind:value={pairing.label}
      placeholder="e.g. Dr. Smith's MacBook"
      disabled={pairing.busy}
    />
  </div>

  <div class="discovery">
    <h4>Found on your network</h4>
    {#if pairing.scanning}<p class="hint" role="status">Scanning…</p>{/if}
    {#if pairing.scanError}
      <p class="error-detail" role="alert">{pairing.scanError}</p>
    {/if}
    {#if !pairing.scanning && pairing.deduped.length === 0}
      <p class="hint">
        No servers found. Make sure the office server is running and on the same network, or paste
        a pairing URL below.
      </p>
    {/if}
    <ul class="servers">
      {#each pairing.deduped as d (d.instance_name)}
        {@const isPending = pairing.pendingDiscovered?.instance_name === d.instance_name}
        <li class="server-item">
          <div class="server-row">
            <div class="server-info">
              <strong class="server-name">{friendlyName(d)}</strong>
              {#if d.host && d.host !== friendlyName(d)}
                <span class="server-host">{d.host}</span>
              {/if}
            </div>
            <button
              type="button"
              class="btn-primary small"
              disabled={pairing.busy}
              onclick={() => pairing.startDiscoveredPin(d)}
            >
              {isPending ? 'Enter code' : 'Connect'}
            </button>
          </div>
          {#if isPending}
            <div class="pin-box">
              <label class="pin-label" for="ob-pair-pin">
                Enter the 6-digit code shown on <strong>{friendlyName(d)}</strong>
              </label>
              <div class="pin-controls">
                <input
                  id="ob-pair-pin"
                  type="text"
                  inputmode="numeric"
                  autocomplete="one-time-code"
                  maxlength="6"
                  placeholder="123456"
                  bind:value={pairing.pinCode}
                  disabled={pairing.busy}
                  onkeydown={(e) => {
                    if (e.key === 'Enter' && !pairing.busy) void pairing.submitDiscoveredPin();
                    if (e.key === 'Escape' && !pairing.busy) pairing.cancelDiscoveredPin();
                  }}
                />
                <button
                  type="button"
                  class="btn-primary small"
                  disabled={pairing.busy}
                  onclick={() => void pairing.submitDiscoveredPin()}
                >
                  {pairing.busy ? 'Pairing…' : 'Pair'}
                </button>
                <button
                  type="button"
                  class="btn-secondary small"
                  disabled={pairing.busy}
                  onclick={() => pairing.cancelDiscoveredPin()}
                >
                  Cancel
                </button>
              </div>
            </div>
          {/if}
        </li>
      {/each}
    </ul>
    <button
      type="button"
      class="btn-secondary"
      onclick={() => void pairing.rescan()}
      disabled={pairing.scanning || pairing.busy}
    >
      {pairing.scanning ? 'Scanning…' : 'Rescan'}
    </button>
  </div>

  <div class="paste">
    <h4>Or paste a pairing URL</h4>
    <input
      aria-label="Pairing URL"
      bind:value={pairing.pasteUrl}
      placeholder="ferriscribe://pair?..."
      disabled={pairing.busy}
      onkeydown={(e) => {
        if (e.key === 'Enter' && !pairing.busy) void pairing.pairFromUrl();
      }}
    />
    <button
      type="button"
      class="btn-primary"
      disabled={pairing.busy}
      onclick={() => void pairing.pairFromUrl()}
    >
      {pairing.busy ? 'Pairing…' : 'Pair'}
    </button>
  </div>

  {#if pairing.error}
    <p class="error-detail" role="alert">{pairing.error}</p>
  {/if}

  <div class="actions">
    <button type="button" class="btn-secondary" onclick={onBack} disabled={pairing.busy}>
      ← Back
    </button>
    <button type="button" class="btn-skip" onclick={onSkip} disabled={pairing.busy}>
      Skip — I'll set this up later
    </button>
  </div>
{/if}

<style>
  h2 {
    font-size: 18px;
    font-weight: 600;
    margin: 0 0 4px;
    color: var(--text-primary);
  }
  h4 {
    font-size: 13px;
    font-weight: 600;
    margin: 14px 0 8px;
    color: var(--text-secondary);
  }
  .hint {
    font-size: 13px;
    color: var(--text-secondary);
    margin: 0 0 12px;
    line-height: 1.5;
  }
  .field {
    display: flex;
    flex-direction: column;
    gap: 4px;
    margin-bottom: 8px;
  }
  label {
    font-size: 11px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--text-secondary);
  }
  input {
    height: 32px;
    padding: 0 10px;
    font-size: 13px;
    color: var(--text-primary);
    background-color: var(--bg-input);
    border: 1px solid var(--border-input);
    border-radius: var(--radius-sm);
    box-sizing: border-box;
  }
  input:focus {
    border-color: var(--border-focus);
  }
  .servers {
    list-style: none;
    padding: 0;
    margin: 0 0 8px;
  }
  .server-item {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding: 8px 0;
    border-bottom: 1px solid var(--border);
    font-size: 13px;
  }
  .server-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
  }
  .server-info {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .server-name {
    color: var(--text-primary);
  }
  .server-host {
    font-size: 12px;
    color: var(--text-secondary);
    font-family: var(--font-mono);
  }
  .pin-box {
    display: flex;
    flex-direction: column;
    gap: 6px;
    padding: 10px;
    background-color: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
  }
  .pin-label {
    font-size: 12px;
    text-transform: none;
    letter-spacing: normal;
    font-weight: 500;
    color: var(--text-secondary);
  }
  .pin-controls {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }
  .pin-controls input {
    width: 120px;
    font-family: var(--font-mono);
    letter-spacing: 0.12em;
  }
  .summary-card {
    padding: 14px;
    background-color: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .summary-header {
    display: flex;
    align-items: center;
    gap: 10px;
  }
  .summary-header strong {
    color: var(--text-primary);
  }
  .status-badge {
    width: 24px;
    height: 24px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border-radius: 50%;
    background-color: var(--success-solid);
    color: var(--text-inverse);
    font-weight: 700;
    font-size: 13px;
    flex-shrink: 0;
  }
  .summary-address {
    font-size: 12px;
    color: var(--text-secondary);
  }
  .summary-address code {
    font-family: var(--font-mono);
  }
  .summary-grid {
    display: grid;
    grid-template-columns: max-content 1fr;
    gap: 6px 14px;
    margin: 0;
    font-size: 13px;
  }
  .summary-grid dt {
    color: var(--text-secondary);
  }
  .summary-grid dd {
    margin: 0;
    color: var(--text-primary);
    font-weight: 500;
    overflow-wrap: anywhere;
  }
  .callout.warning {
    padding: 10px 12px;
    border-radius: var(--radius-md);
    background-color: var(--warning-bg);
    color: var(--warning-text);
    border: 1px solid color-mix(in srgb, var(--warning) 45%, var(--border));
    font-size: 12px;
    line-height: 1.45;
  }
  .summary-footer {
    display: flex;
    justify-content: flex-start;
  }
  .btn-danger-outline {
    padding: 6px 12px;
    font-size: 12px;
    font-weight: 500;
    color: var(--danger-text);
    background-color: transparent;
    border: 1px solid var(--danger);
    border-radius: var(--radius-sm);
    cursor: pointer;
  }
  .btn-danger-outline:hover:not(:disabled) {
    background-color: var(--danger-solid);
    color: var(--text-inverse);
  }
  .btn-danger-outline:disabled {
    opacity: 0.6;
    cursor: not-allowed;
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
    padding: 5px 12px;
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
    padding: 8px 18px;
    font-size: 13px;
    font-weight: 600;
    color: var(--text-inverse);
    background-color: var(--accent-solid);
    border: none;
    border-radius: var(--radius-sm);
    cursor: pointer;
  }
  .btn-primary.small {
    padding: 5px 12px;
    font-size: 12px;
  }
  .btn-primary:hover:not(:disabled) {
    background-color: var(--accent-solid-hover);
  }
  .btn-primary:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }
  .paste {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .error-detail {
    font-size: 12px;
    color: var(--danger-text);
    margin: 8px 0 0;
  }
  .actions {
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: 10px;
    margin-top: 16px;
    flex-wrap: wrap;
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
