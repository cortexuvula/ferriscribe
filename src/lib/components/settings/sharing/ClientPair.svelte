<script lang="ts">
  import { invoke } from '@tauri-apps/api/core';
  import { onMount, onDestroy } from 'svelte';
  import { settings } from '../../../stores/settings.svelte';
  import { remoteAi } from '../../../stores/remoteAi.svelte';
  import { confirmDialog } from '../../../stores/confirm.svelte';
  import { formatError } from '../../../types/errors';
  import {
    usePairing,
    friendlyName,
    formatShortFingerprint,
    type PairedConnection,
  } from '../../../composables/usePairing.svelte';

  type Props = {
    onStatusChange?: () => void;
  };
  let { onStatusChange }: Props = $props();

  // Shared pairing state machine (discovery, dedupe, URL parsing, pairing
  // call) — see usePairing.svelte.ts. On success, reload this panel's
  // paired-connection display and notify the parent Sharing panel so sync
  // controls refresh immediately.
  let pairedConn = $state<PairedConnection | null>(null);
  let unpairBusy = $state(false);
  let disposed = false;

  async function loadPaired() {
    try {
      const conn = await invoke<PairedConnection | null>('paired_endpoint');
      if (!disposed) pairedConn = conn;
    } catch {
      if (!disposed) pairedConn = null;
    }
  }

  const pairing = usePairing(async () => {
    await loadPaired();
    onStatusChange?.();
  });

  async function unpair() {
    const ok = await confirmDialog({
      title: 'Unpair from office server?',
      message: 'Unpair from this office server? Content sync with the server will stop.',
      confirmLabel: 'Unpair',
      danger: true,
    });
    if (!ok || disposed) return;
    unpairBusy = true;
    pairing.error = null;
    try {
      await invoke('unpair');
      await settings.load();
      remoteAi.reset();
      if (disposed) return;
      pairedConn = null;
      onStatusChange?.();
      // Repopulate the discovery list so the connect form is immediately useful.
      pairing.rescan();
    } catch (e) {
      if (!disposed) pairing.error = formatError(e);
    } finally {
      if (!disposed) unpairBusy = false;
    }
  }

  function onPairUrlEvent(e: Event) {
    if (disposed) return;
    const detail = (e as CustomEvent<string>).detail;
    if (typeof detail === 'string' && detail.trim().startsWith('ferriscribe://pair?')) {
      pairing.pasteUrl = detail.trim();
      void pairing.pairFromUrl();
    }
  }

  onMount(() => {
    window.addEventListener('ferriscribe-pair-url', onPairUrlEvent);
    void (async () => {
      await loadPaired();
      if (disposed) return;
      if (!pairedConn) {
        // Pre-fill the label from the OS hostname so the office server
        // always sees a meaningful computer name.
        await pairing.prefillLabel();
        if (disposed) return;
        pairing.rescan();
      }
    })();
  });

  onDestroy(() => {
    disposed = true;
    window.removeEventListener('ferriscribe-pair-url', onPairUrlEvent);
    pairing.dispose();
  });
</script>

<section>
  <h3>Connect to an office server</h3>
  {#if pairedConn}
    <div class="paired-status">
      <div class="status-line">
        <span class="status-icon" aria-hidden="true">✓</span>
        <strong>Paired</strong>
      </div>
      <dl class="paired-details">
        <dt>Office server address</dt>
        <dd><code>{pairedConn.lan ?? pairedConn.tailscale ?? 'unknown'}</code></dd>
        <dt>This computer's label on the server</dt>
        <dd>{pairedConn.label}</dd>
      </dl>
      <p class="hint">
        Models from the office server are available under Settings &rarr; AI Models.
      </p>
      <button type="button" class="btn btn-danger" disabled={unpairBusy} onclick={unpair}>
        {unpairBusy ? 'Unpairing…' : 'Unpair'}
      </button>
      {#if pairing.error}<div class="error" role="alert">{pairing.error}</div>{/if}
    </div>
  {:else}
    <div class="label-row">
      <label for="ferri-pair-label">This computer's label</label>
      <input
        id="ferri-pair-label"
        bind:value={pairing.label}
        placeholder="e.g. Dr. Smith's MacBook, Room 6"
      />
      <small class="hint">Shown in the Connected clients panel on the office server.</small>
    </div>

    <div class="discovery">
      <h4>Found on your network</h4>
      {#if pairing.scanning}<p class="hint">Scanning…</p>{/if}
      {#if pairing.scanError}
        <p class="error" role="alert">{pairing.scanError}</p>
      {/if}
      {#if !pairing.scanning && pairing.deduped.length === 0}
        <p class="hint">No servers found. Either no office server is running,
        or your Wi-Fi blocks discovery (UniFi / Meraki client isolation).
        Use the QR or code option below.</p>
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
                class="btn btn-primary"
                disabled={pairing.busy}
                onclick={() => pairing.startDiscoveredPin(d)}
              >
                {isPending ? 'Enter code' : 'Connect'}
              </button>
            </div>
            {#if isPending}
              {@const shortFp = formatShortFingerprint(d.tls_fingerprint)}
              <div class="pin-box">
                <label class="pin-label" for="client-pair-pin">
                  Enter the 6-digit code shown on <strong>{friendlyName(d)}</strong>
                </label>
                {#if shortFp}
                  <p class="tls-fingerprint" data-testid="tls-fingerprint-snippet">
                    TLS fingerprint: <code>{shortFp}</code>
                  </p>
                {/if}
                <div class="pin-controls">
                  <input
                    id="client-pair-pin"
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
                    class="btn btn-primary"
                    disabled={pairing.busy}
                    onclick={() => void pairing.submitDiscoveredPin()}
                  >
                    {pairing.busy ? 'Pairing…' : 'Pair'}
                  </button>
                  <button
                    type="button"
                    class="btn"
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
      <button type="button" class="btn" onclick={() => pairing.rescan()} disabled={pairing.scanning || pairing.busy}>
        {pairing.scanning ? 'Scanning…' : 'Rescan'}
      </button>
    </div>

    <div class="paste">
      <h4>Or paste a pairing URL</h4>
      <input
        bind:value={pairing.pasteUrl}
        placeholder="ferriscribe://pair?..."
        disabled={pairing.busy}
        onkeydown={(e) => {
          if (e.key === 'Enter' && !pairing.busy) void pairing.pairFromUrl();
        }}
      />
      <button type="button" class="btn btn-primary" disabled={pairing.busy} onclick={() => void pairing.pairFromUrl()}>
        {pairing.busy ? 'Pairing…' : 'Pair'}
      </button>
    </div>

    {#if pairing.error}<div class="error" role="alert">{pairing.error}</div>{/if}
  {/if}
</section>

<style>
  .error { color: var(--danger-text); margin-top: 0.5rem; }
  .hint { color: var(--text-secondary); }

  .servers { list-style: none; padding: 0; margin: 0 0 0.5rem 0; }
  .server-item {
    display: flex;
    flex-direction: column;
    gap: 0.5rem;
    padding: 0.6rem 0;
    border-bottom: 1px solid var(--border);
  }
  .server-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 1rem;
  }
  .server-info { display: flex; flex-direction: column; gap: 0.15rem; }
  .server-name { font-size: 1rem; }
  .server-host {
    font-size: 0.85rem;
    color: var(--text-secondary);
    font-family: var(--font-mono);
  }
  .pin-box {
    display: flex;
    flex-direction: column;
    gap: 0.4rem;
    padding: 0.65rem 0.75rem;
    background: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
  }
  .pin-label {
    font-size: 0.85rem;
    color: var(--text-secondary);
  }
  .tls-fingerprint {
    margin: 0;
    font-size: 0.8rem;
    color: var(--text-secondary);
  }
  .tls-fingerprint code {
    font-family: var(--font-mono);
    color: var(--text-primary);
  }
  .pin-controls {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    flex-wrap: wrap;
  }
  .pin-controls input {
    width: 8.5rem;
    padding: 0.4rem 0.6rem;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--bg-input);
    color: var(--text-primary);
    font-family: var(--font-mono);
    letter-spacing: 0.12em;
  }

  .label-row {
    display: flex;
    flex-direction: column;
    gap: 0.3rem;
    margin-bottom: 1rem;
  }
  .label-row label { font-weight: 600; font-size: 0.95rem; }
  .label-row input {
    padding: 0.4rem 0.6rem;
    border: 1px solid var(--border);
    border-radius: 0.375rem;
    background: var(--bg-input);
    color: var(--text-primary);
  }

  .paste { margin-top: 1.5rem; display: flex; flex-direction: column; gap: 0.5rem; }
  .paste input {
    padding: 0.4rem 0.6rem;
    border: 1px solid var(--border);
    border-radius: 0.375rem;
    background: var(--bg-input);
    color: var(--text-primary);
  }

  .paired-status {
    padding: 1rem;
    border: 1px solid var(--border);
    border-radius: 0.5rem;
    background: var(--bg-card);
  }
  .status-line {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    margin-bottom: 0.75rem;
    font-size: 1rem;
  }
  .status-icon {
    width: 1.4rem;
    height: 1.4rem;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border-radius: 50%;
    background: var(--success-solid);
    color: var(--text-inverse);
    font-weight: 700;
  }
  .paired-details {
    display: grid;
    grid-template-columns: max-content 1fr;
    gap: 0.4rem 1rem;
    margin: 0 0 0.75rem 0;
    font-size: 0.92rem;
  }
  .paired-details dt { color: var(--text-secondary); }
  .paired-details dd { margin: 0; }
  .paired-details code {
    font-family: var(--font-mono);
  }

  .btn {
    border: 1px solid var(--border);
    background: var(--bg-tertiary);
    color: var(--text-primary);
    padding: 0.4rem 0.9rem;
    border-radius: 0.375rem;
    font-weight: 500;
    cursor: pointer;
    transition: background-color 0.12s ease, border-color 0.12s ease;
  }
  .btn:hover:not(:disabled) {
    background: var(--bg-hover);
    border-color: var(--accent);
  }
  .btn:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }
  .btn-primary {
    background: var(--accent-solid);
    border-color: transparent;
    color: var(--text-inverse);
  }
  .btn-primary:hover:not(:disabled) {
    background: var(--accent-solid-hover);
    border-color: transparent;
    color: var(--text-inverse);
  }
  .btn-danger {
    border-color: color-mix(in srgb, var(--danger) 45%, transparent);
    color: var(--danger-text);
  }
  .btn-danger:hover:not(:disabled) {
    background: var(--danger-solid);
    border-color: transparent;
    color: var(--text-inverse);
  }
</style>
