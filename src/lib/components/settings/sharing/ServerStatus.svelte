<script lang="ts">
  import { invoke } from '@tauri-apps/api/core';
  import { listen } from '@tauri-apps/api/event';
  import { onMount, tick } from 'svelte';
  import PairingQr from './PairingQr.svelte';
  import { renameClient } from '../../../api/sharing';
  import { confirmDialog } from '../../../stores/confirm.svelte';
  import { formatError } from '../../../types/errors';
  import { officeConcurrencyHint } from '../../../utils/providerHints';
  import Callout from '../Callout.svelte';

  type Props = {
    onstopped?: () => void;
  };
  let { onstopped }: Props = $props();

  type SharingStatus = {
    enabled: boolean;
    ollama_ok: boolean;
    whisper_ok: boolean;
    stt_engine: string;
    stt_model: string;
    lmstudio_ok: boolean;
    omlx_ok: boolean;
    mdns_ok: boolean;
    pairing_ok: boolean;
    paired_clients: number;
  };

  // These drive the template and are reassigned in async callbacks, so they
  // MUST be $state in Svelte 5 runes mode — plain `let` reassignment isn't
  // tracked and the UI wouldn't refresh on poll/event.
  let qrPayload = $state('');
  let clients = $state<{ id: number; label: string }[]>([]);
  let status = $state<SharingStatus | null>(null);
  let pollHandle: ReturnType<typeof setInterval>;

  let editingId = $state<number | null>(null);
  let draftLabel = $state('');
  let editError = $state<string | null>(null);
  let editInputEl = $state<HTMLInputElement | null>(null);

  let disposed = false;
  let refreshSeq = 0;
  let qrSeq = 0;
  let qrBusy = $state(false);
  let revokingId = $state<number | null>(null);
  let stopping = $state(false);
  let actionError = $state<string | null>(null);

  async function refresh() {
    if (disposed) return;
    const seq = ++refreshSeq;
    try {
      const nextStatus = await invoke<SharingStatus>('sharing_status');
      if (disposed || seq !== refreshSeq) return;
      status = nextStatus;
      // Don't clobber the input the user is typing in.
      if (editingId === null) {
        const nextClients = await invoke<{ id: number; label: string }[]>('list_paired_clients');
        if (disposed || seq !== refreshSeq) return;
        if (editingId === null) {
          clients = nextClients;
        }
      }
    } catch (e) {
      if (!disposed && seq === refreshSeq) {
        console.error('Failed to refresh sharing status:', e);
      }
    }
  }

  async function regenQr() {
    if (disposed || qrBusy) return;
    const seq = ++qrSeq;
    qrBusy = true;
    actionError = null;
    try {
      const nextQr = await invoke<string>('pairing_qr');
      if (disposed || seq !== qrSeq) return;
      qrPayload = nextQr;
    } catch (e) {
      if (!disposed && seq === qrSeq) {
        actionError = formatError(e) || 'Could not generate a new pairing code.';
      }
    } finally {
      if (!disposed && seq === qrSeq) {
        qrBusy = false;
      }
    }
  }

  async function revoke(id: number) {
    if (disposed || revokingId !== null || stopping) return;
    if (editingId === id) cancelEdit();
    revokingId = id;
    actionError = null;
    try {
      await invoke('revoke_client', { id });
      if (disposed) return;
      await refresh();
    } catch (e) {
      if (!disposed) {
        actionError = formatError(e) || 'Could not revoke client.';
      }
    } finally {
      if (!disposed) {
        revokingId = null;
      }
    }
  }

  async function startEdit(c: { id: number; label: string }) {
    editingId = c.id;
    draftLabel = c.label;
    editError = null;
    await tick();
    if (disposed) return;
    editInputEl?.focus();
    editInputEl?.select();
  }

  function cancelEdit() {
    editingId = null;
    draftLabel = '';
    editError = null;
  }

  async function commitEdit() {
    if (editingId === null || disposed) return;
    const trimmed = draftLabel.trim();
    if (!trimmed) {
      editError = 'Label cannot be empty.';
      return;
    }
    editError = null;
    try {
      await renameClient(editingId, trimmed);
      if (disposed) return;
      editingId = null;
      draftLabel = '';
      await refresh();
    } catch (e) {
      if (!disposed) {
        editError = formatError(e);
      }
    }
  }

  function onEditKeydown(e: KeyboardEvent) {
    if (e.key === 'Enter') {
      e.preventDefault();
      commitEdit();
    } else if (e.key === 'Escape') {
      e.preventDefault();
      cancelEdit();
    }
  }

  async function stop() {
    if (disposed || stopping) return;
    const ok = await confirmDialog({
      title: 'Stop sharing?',
      message:
        "Paired clinicians will lose access to this server's AI models until it is restarted.",
      confirmLabel: 'Stop sharing',
      danger: true,
    });
    if (!ok || disposed) return;
    stopping = true;
    actionError = null;
    try {
      await invoke('stop_sharing');
      if (!disposed) {
        onstopped?.();
      }
    } catch (e) {
      if (!disposed) {
        actionError = formatError(e) || 'Could not stop sharing.';
      }
    } finally {
      if (!disposed) {
        stopping = false;
      }
    }
  }

  onMount(() => {
    disposed = false;
    void refresh().then(() => {
      if (!disposed) void regenQr();
    });
    pollHandle = setInterval(() => {
      void refresh();
    }, 5000);

    // When the ReadinessWatcher brings a late-arriving upstream online (e.g.
    // LM Studio finishing its boot after a login launch), invalidate the
    // cache immediately and refresh, instead of waiting up to 5s for the poll.
    //
    // Race guard: if the component unmounts before `listen()` resolves, the
    // cleanup below runs with unlistenFn still undefined and the listener
    // would leak (calling refresh() on a dead component forever). Track a
    // `disposed` flag so a late resolution unregisters immediately.
    let unlistenFn: (() => void) | undefined;
    listen('sharing-readiness-changed', () => {
      if (!disposed) void refresh();
    })
      .then((un) => {
        if (disposed) {
          un(); // already unmounted — unregister now
        } else {
          unlistenFn = un;
        }
      })
      .catch((e) => {
        if (!disposed) {
          console.error('Failed to listen for sharing readiness changes:', e);
        }
      });

    return () => {
      disposed = true;
      refreshSeq += 1;
      qrSeq += 1;
      clearInterval(pollHandle);
      unlistenFn?.();
    };
  });

  const checks: { key: keyof SharingStatus; label: string; offHint?: string }[] = $derived([
    { key: 'ollama_ok', label: 'Ollama' },
    { key: 'whisper_ok', label: status?.stt_engine === 'cohere' ? 'Cohere Transcribe 2.0' : 'Whisper' },
    {
      key: 'lmstudio_ok',
      label: 'LM Studio',
      offHint: 'LM Studio is not running yet. It will appear automatically once its local server starts.',
    },
    {
      key: 'omlx_ok',
      label: 'oMLX',
      offHint: 'oMLX is not running yet. It will appear automatically once its local server starts.',
    },
    { key: 'mdns_ok', label: 'mDNS' },
    { key: 'pairing_ok', label: 'Pairing' },
  ]);
</script>

<section>
  <h3>This machine is the office server</h3>

  <div class="status-panel" aria-label="Sharing service health">
    {#each checks as c (c.key)}
      {@const ok = !!status?.[c.key]}
      <div class="status-row" class:ok class:fail={!ok} title={!ok && c.offHint ? c.offHint : ''}>
        <span class="status-icon" aria-hidden="true">{ok ? '✓' : '✗'}</span>
        <span class="status-label">{c.label}{#if c.key === 'whisper_ok' && status?.stt_model} · {status.stt_model}{/if}</span>
        <span class="status-state">{ok ? 'OK' : 'Not running'}</span>
      </div>
    {/each}
  </div>

  <div class="concurrency-hint">
    <Callout kind="info" role="note">{officeConcurrencyHint()}</Callout>
  </div>

  <div class="grid">
    <div>
      <h4>Pairing</h4>
      <PairingQr payload={qrPayload} />
      <button class="btn" disabled={qrBusy || stopping} onclick={regenQr}>
        {qrBusy ? 'Generating…' : 'New code'}
      </button>
    </div>
    <div>
      <h4>Connected clients ({clients.length})</h4>
      {#if clients.length === 0}
        <p class="hint">No clinicians paired yet. Have them open
        Settings &rarr; Sharing &rarr; "This machine connects to an office server"
        and either pick this server from the list or scan the QR.</p>
      {:else}
        <ul class="clients">
          {#each clients as c (c.id)}
            <li>
              {#if editingId === c.id}
                <input
                  class="edit-input"
                  bind:this={editInputEl}
                  bind:value={draftLabel}
                  onkeydown={onEditKeydown}
                  aria-label="Rename client"
                />
                <button
                  class="btn btn-icon"
                  title="Save"
                  aria-label="Save"
                  onclick={commitEdit}>✓</button>
                <button
                  class="btn btn-icon"
                  title="Cancel"
                  aria-label="Cancel"
                  onclick={cancelEdit}>✕</button>
              {:else}
                <span class="client-label">{c.label}</span>
                <button
                  class="btn btn-icon"
                  title="Rename"
                  aria-label="Rename {c.label}"
                  onclick={() => startEdit(c)}>✎</button>
              {/if}
              <button
                class="btn btn-revoke"
                disabled={revokingId !== null || stopping}
                onclick={() => revoke(c.id)}
              >
                {revokingId === c.id ? 'Revoking…' : 'Revoke'}
              </button>
            </li>
            {#if editingId === c.id && editError}
              <li class="edit-error">{editError}</li>
            {/if}
          {/each}
        </ul>
      {/if}
    </div>
  </div>
  {#if actionError}
    <p class="action-error" role="alert">{actionError}</p>
  {/if}
  <button class="btn btn-danger" disabled={stopping} onclick={stop}>
    {stopping ? 'Stopping…' : 'Stop sharing'}
  </button>
</section>

<style>
  .concurrency-hint { margin-top: 0.75rem; overflow-wrap: anywhere; }
  .grid { display: grid; grid-template-columns: 1fr 1fr; gap: 2rem; }
  .clients { list-style: none; padding: 0; }
  .clients li {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    padding: 0.25rem 0;
  }
  .hint { color: var(--text-secondary); }

  .status-panel {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(160px, 1fr));
    gap: 0.5rem;
    padding: 0.75rem;
    border: 1px solid var(--border);
    border-radius: 0.5rem;
    background: var(--bg-card);
  }
  .status-row {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    font-size: 0.9rem;
  }
  .status-icon {
    width: 1.25rem;
    height: 1.25rem;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border-radius: 50%;
    font-weight: 700;
    color: var(--text-inverse);
  }
  .status-row.ok .status-icon { background: var(--success-solid); }
  .status-row.fail .status-icon { background: var(--danger-solid); }
  .status-label { font-weight: 600; }
  .status-state { color: var(--text-secondary); margin-left: auto; }
  .status-row.fail .status-state { color: var(--danger-text); }

  .btn {
    border: 1px solid var(--border);
    background: var(--bg-tertiary);
    color: var(--text-primary);
    padding: 0.4rem 0.9rem;
    border-radius: 0.375rem;
    font-weight: 500;
    transition: background-color 0.12s ease, border-color 0.12s ease;
  }
  .btn:hover:not(:disabled) {
    background: var(--bg-hover);
    border-color: var(--accent);
  }
  .btn-revoke { padding: 0.2rem 0.6rem; font-size: 0.85rem; }
  .btn-danger {
    margin-top: 1rem;
    border-color: color-mix(in srgb, var(--danger) 45%, transparent);
    color: var(--danger-text);
  }
  .btn-danger:hover:not(:disabled) {
    background: var(--danger-solid);
    border-color: transparent;
    color: var(--text-inverse);
  }
  .client-label { flex: 1; }
  .edit-input {
    flex: 1;
    padding: 0.2rem 0.45rem;
    border: 1px solid var(--border);
    border-radius: 0.3rem;
    background: var(--bg-input);
    color: var(--text-primary);
    font: inherit;
  }
  .btn-icon {
    padding: 0.15rem 0.45rem;
    font-size: 0.95rem;
    line-height: 1;
  }
  .edit-error {
    color: var(--danger-text);
    font-size: 0.85rem;
    padding-left: 0.25rem;
  }
  .action-error {
    color: var(--danger-text);
    font-size: 0.9rem;
    margin: 0.75rem 0 0;
  }
</style>
