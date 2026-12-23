<script lang="ts">
  import { endpointOfflineStore } from '../stores/endpointOffline.svelte';
  import { pushOverlay, isTopmostOverlay, anyOverlayOpen, trapTabWithin } from '../stores/overlay';
  import type {
    EndpointOfflinePayload,
    OfflineReason,
    ServiceKind,
  } from '../api/invokeWithOfflineHandling';

  type Props = {
    onopenSettings: (service: ServiceKind) => void;
  };
  const { onopenSettings }: Props = $props();

  let root: HTMLDivElement | undefined = $state(undefined);
  let retryBtn: HTMLButtonElement | undefined = $state(undefined);
  let restoreFocus: HTMLElement | null = null;
  let skipRestoreFocus = false;

  // Register on the shared overlay stack so global shortcuts (e.g. Record tab
  // Space-to-record) stand down, Escape only dismisses the topmost overlay,
  // focus starts on Retry, and focus returns to the invoker on close unless
  // transitioning directly into another open overlay (e.g. SettingsDialog).
  $effect(() => {
    if (endpointOfflineStore.state && root) {
      skipRestoreFocus = false;
      const unregister = pushOverlay(root);
      restoreFocus = (document.activeElement as HTMLElement) ?? null;
      (retryBtn ?? root).focus();
      return () => {
        unregister();
        const shouldRestore = !skipRestoreFocus && !anyOverlayOpen();
        skipRestoreFocus = false;
        if (shouldRestore && restoreFocus?.isConnected) {
          restoreFocus.focus();
        }
        restoreFocus = null;
      };
    }
  });

  function reasonSentence(payload: EndpointOfflinePayload): string {
    const { reason, provider_name, endpoint } = payload;
    switch (reason as OfflineReason) {
      case 'ConnectionRefused':
        return `The ${provider_name} server at ${endpoint} didn't respond.`;
      case 'Timeout':
        return `The ${provider_name} server at ${endpoint} took too long to respond.`;
      case 'DnsFailure':
        return `The address "${endpoint}" couldn't be found on the network.`;
      case 'TlsFailure':
        return `Couldn't establish a secure connection to ${provider_name} at ${endpoint}.`;
    }
  }

  function onRetry() {
    endpointOfflineStore._resolve('retry');
  }
  function onCancel() {
    endpointOfflineStore._resolve('cancel');
  }
  function onOpenSettingsClick() {
    skipRestoreFocus = true;
    if (endpointOfflineStore.state) {
      onopenSettings(endpointOfflineStore.state.payload.service);
    }
    endpointOfflineStore._resolve('opened_settings');
  }

  function onKeydown(e: KeyboardEvent) {
    if (!endpointOfflineStore.state || !root) return;
    if (e.key === 'Escape') {
      if (!isTopmostOverlay(root)) return;
      e.preventDefault();
      onCancel();
      return;
    }
    trapTabWithin(root, e);
  }

  function onBackdrop(e: MouseEvent) {
    if (e.target === e.currentTarget) {
      onCancel();
    }
  }
</script>

<svelte:window onkeydown={onKeydown} />

{#if endpointOfflineStore.state}
  <div
    bind:this={root}
    class="modal-backdrop"
    role="presentation"
    tabindex="-1"
    onclick={onBackdrop}
  >
    <div
      role="alertdialog"
      aria-modal="true"
      aria-labelledby="endpoint-offline-title"
      aria-describedby="endpoint-offline-body"
      class="modal"
      tabindex="-1"
    >
      <h2 id="endpoint-offline-title">Office server isn't responding</h2>
      <div id="endpoint-offline-body">
        <p>{reasonSentence(endpointOfflineStore.state.payload)}</p>
        <p>Common causes:</p>
        <ul>
          <li>The server app isn't running on the host computer</li>
          <li>The host computer is asleep or has lost network connectivity</li>
          <li>The address in Settings has changed</li>
        </ul>
        {#if endpointOfflineStore.state.recordingSaved}
          <p><strong>Your recording is saved.</strong> You can process it once the server is back online.</p>
        {:else}
          <p>Retry once the server is back online, or open Settings to check the server address.</p>
        {/if}
      </div>
      <div class="modal-actions">
        <button type="button" onclick={onOpenSettingsClick}>
          Open Settings
        </button>
        <button type="button" onclick={onCancel}>
          Cancel
        </button>
        <button type="button" class="primary" bind:this={retryBtn} onclick={onRetry}>
          Retry
        </button>
      </div>
    </div>
  </div>
{/if}

<style>
  .modal-backdrop {
    position: fixed;
    inset: 0;
    background: var(--scrim);
    display: flex;
    align-items: center;
    justify-content: center;
    z-index: 3000;
  }
  .modal-backdrop:focus {
    outline: none;
  }
  .modal {
    background: var(--bg-card);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    padding: 1.5rem;
    width: min(32rem, calc(100vw - 32px));
    max-width: 700px;
    display: flex;
    flex-direction: column;
    gap: 1rem;
    box-shadow: var(--shadow-lg);
    color: var(--text-primary);
  }
  h2 {
    margin: 0;
    font-size: 1.25rem;
    color: var(--text-primary);
  }
  ul {
    margin: 0.5rem 0;
    padding-left: 1.5rem;
  }
  .modal-actions {
    display: flex;
    justify-content: flex-end;
    gap: 0.5rem;
    padding-top: 0.5rem;
    border-top: 1px solid var(--border);
  }
  button {
    padding: 0.4rem 1rem;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    cursor: pointer;
    background: var(--bg-secondary);
    color: var(--text-primary);
  }
  button:hover:not(:disabled) {
    background: var(--bg-hover);
  }
  button:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  button.primary {
    background: var(--accent-solid);
    color: var(--text-inverse);
    border-color: transparent;
    cursor: pointer;
  }
  button.primary:hover:not(:disabled) {
    background: var(--accent-solid-hover);
  }
  button.primary:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }
</style>
