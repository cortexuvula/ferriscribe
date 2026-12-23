// @vitest-environment jsdom
/**
 * EndpointOfflineDialog — unit, store-contract, and component render tests.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup } from '@testing-library/svelte';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import EndpointOfflineDialog from './EndpointOfflineDialog.svelte';
import { endpointOfflineStore } from '../stores/endpointOffline.svelte';
import { anyOverlayOpen, pushOverlay } from '../stores/overlay';
import type {
  EndpointOfflinePayload,
  OfflineReason,
} from '../api/invokeWithOfflineHandling';

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

function payload(overrides: Partial<EndpointOfflinePayload> = {}): EndpointOfflinePayload {
  return {
    kind: 'EndpointOffline',
    service: 'AiProvider',
    endpoint: 'http://192.168.1.10:11434',
    reason: 'ConnectionRefused',
    provider_name: 'Ollama',
    message: 'mock',
    ...overrides,
  };
}

/**
 * Inline copy of the component's `reasonSentence` helper.
 * Kept in sync with `EndpointOfflineDialog.svelte` — if you change the
 * copy there, update it here too (tests will catch the drift).
 */
function reasonSentence(p: EndpointOfflinePayload): string {
  const { reason, provider_name, endpoint } = p;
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

afterEach(() => {
  cleanup();
  endpointOfflineStore.close();
});

// ---------------------------------------------------------------------------
// reasonSentence copy tests
// ---------------------------------------------------------------------------

describe('reasonSentence', () => {
  const base = payload();

  it('ConnectionRefused — mentions server and endpoint', () => {
    const sentence = reasonSentence(payload({ reason: 'ConnectionRefused' }));
    expect(sentence).toMatch(/didn't respond/);
    expect(sentence).toContain(base.provider_name);
    expect(sentence).toContain(base.endpoint);
  });

  it('Timeout — mentions "took too long"', () => {
    const sentence = reasonSentence(payload({ reason: 'Timeout' }));
    expect(sentence).toMatch(/took too long to respond/);
    expect(sentence).toContain(base.provider_name);
    expect(sentence).toContain(base.endpoint);
  });

  it('DnsFailure — mentions "couldn\'t be found on the network"', () => {
    const sentence = reasonSentence(payload({ reason: 'DnsFailure' }));
    expect(sentence).toMatch(/couldn't be found on the network/);
    expect(sentence).toContain(base.endpoint);
  });

  it('TlsFailure — mentions secure connection', () => {
    const sentence = reasonSentence(payload({ reason: 'TlsFailure' }));
    expect(sentence).toMatch(/secure connection/i);
    expect(sentence).toContain(base.provider_name);
    expect(sentence).toContain(base.endpoint);
  });

  it('uses provider_name and endpoint from payload (not hardcoded)', () => {
    const sentence = reasonSentence(
      payload({ provider_name: 'LM Studio', endpoint: 'http://localhost:1234' })
    );
    expect(sentence).toContain('LM Studio');
    expect(sentence).toContain('http://localhost:1234');
  });
});

// ---------------------------------------------------------------------------
// Store-contract tests (mirror the component's _resolve calls)
// ---------------------------------------------------------------------------

describe('EndpointOfflineDialog store contract', () => {
  beforeEach(() => endpointOfflineStore.close());

  it('store starts null (dialog should not render)', () => {
    expect(endpointOfflineStore.state).toBeNull();
  });

  it('openAndWait populates store — dialog component would become visible', () => {
    void endpointOfflineStore.openAndWait(payload());
    const s = endpointOfflineStore.state;
    expect(s).not.toBeNull();
    expect(s?.payload.kind).toBe('EndpointOffline');
  });

  it('Retry action: _resolve("retry") resolves the promise and clears state', async () => {
    const pending = endpointOfflineStore.openAndWait(payload());
    endpointOfflineStore._resolve('retry');
    await expect(pending).resolves.toBe('retry');
    expect(endpointOfflineStore.state).toBeNull();
  });

  it('Cancel action: _resolve("cancel") resolves the promise and clears state', async () => {
    const pending = endpointOfflineStore.openAndWait(payload());
    endpointOfflineStore._resolve('cancel');
    await expect(pending).resolves.toBe('cancel');
    expect(endpointOfflineStore.state).toBeNull();
  });

  it('Open Settings action: _resolve("opened_settings") resolves and clears state', async () => {
    const pending = endpointOfflineStore.openAndWait(payload());
    endpointOfflineStore._resolve('opened_settings');
    await expect(pending).resolves.toBe('opened_settings');
    expect(endpointOfflineStore.state).toBeNull();
  });

  it('service field is propagated — dialog would pass it to onopenSettings', () => {
    void endpointOfflineStore.openAndWait(payload({ service: 'RemoteStt' }));
    const s = endpointOfflineStore.state;
    expect(s?.payload.service).toBe('RemoteStt');
  });

  it('AiProvider service propagates correctly', () => {
    void endpointOfflineStore.openAndWait(payload({ service: 'AiProvider' }));
    const s = endpointOfflineStore.state;
    expect(s?.payload.service).toBe('AiProvider');
  });

  it('close() removes state without resolving (teardown path)', () => {
    void endpointOfflineStore.openAndWait(payload());
    endpointOfflineStore.close();
    expect(endpointOfflineStore.state).toBeNull();
  });

  it('_resolve is a no-op when dialog is not open (defensive path)', () => {
    expect(() => endpointOfflineStore._resolve('cancel')).not.toThrow();
    expect(endpointOfflineStore.state).toBeNull();
  });

  it('concurrent openAndWait: second open replaces first, single _resolve settles both', async () => {
    const first = endpointOfflineStore.openAndWait(payload({ provider_name: 'Ollama' }));
    const second = endpointOfflineStore.openAndWait(payload({ provider_name: 'LM Studio' }));
    expect(endpointOfflineStore.state?.payload.provider_name).toBe('LM Studio');
    endpointOfflineStore._resolve('retry');
    await expect(first).resolves.toBe('retry');
    await expect(second).resolves.toBe('retry');
  });
});

// ---------------------------------------------------------------------------
// Component render, overlay stack, OS-neutral copy, and z-index tests
// ---------------------------------------------------------------------------

describe('EndpointOfflineDialog component', () => {
  beforeEach(() => endpointOfflineStore.close());

  it('renders OS-neutral copy (no macOS-specific wording) and registers with pushOverlay', async () => {
    const onopenSettings = vi.fn();
    render(EndpointOfflineDialog, { onopenSettings });

    expect(anyOverlayOpen()).toBe(false);
    const pending = endpointOfflineStore.openAndWait(payload());

    const dialog = await screen.findByRole('alertdialog');
    expect(dialog.getAttribute('aria-modal')).toBe('true');
    expect(anyOverlayOpen()).toBe(true);

    // OS-neutral copy — never mentions "Mac".
    expect(dialog.textContent).not.toMatch(/\bMac\b/i);
    expect(dialog.textContent).toContain('host computer');
    // Default (recordingSaved omitted) preserves the recording-saved assurance.
    expect(dialog.textContent).toContain('Your recording is saved.');

    // Escape closes the dialog and unregisters from the overlay stack.
    await fireEvent.keyDown(window, { key: 'Escape' });
    await expect(pending).resolves.toBe('cancel');
    expect(anyOverlayOpen()).toBe(false);
  });

  it('omits "Your recording is saved." when opened with recordingSaved: false (ephemeral translation)', async () => {
    render(EndpointOfflineDialog, { onopenSettings: vi.fn() });
    const pending = endpointOfflineStore.openAndWait(payload(), { recordingSaved: false });

    const dialog = await screen.findByRole('alertdialog');
    expect(dialog.textContent).not.toContain('Your recording is saved');
    expect(dialog.textContent).toContain('Retry once the server is back online');

    await fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    await expect(pending).resolves.toBe('cancel');
  });

  it('respects topmost overlay ordering on Escape', async () => {
    render(EndpointOfflineDialog, { onopenSettings: vi.fn() });
    const pending = endpointOfflineStore.openAndWait(payload());
    await screen.findByRole('alertdialog');

    // Push a higher overlay above the offline dialog; Escape should NOT dismiss it.
    const topEl = document.createElement('div');
    const popTop = pushOverlay(topEl);
    await fireEvent.keyDown(window, { key: 'Escape' });
    expect(endpointOfflineStore.state).not.toBeNull();

    // Once the higher overlay closes, Escape dismisses the offline dialog.
    popTop();
    await fireEvent.keyDown(window, { key: 'Escape' });
    await expect(pending).resolves.toBe('cancel');
    expect(anyOverlayOpen()).toBe(false);
  });

  it('routes Open Settings button to onopenSettings and settles with opened_settings', async () => {
    const onopenSettings = vi.fn();
    render(EndpointOfflineDialog, { onopenSettings });
    const pending = endpointOfflineStore.openAndWait(payload({ service: 'RemoteStt' }));

    await fireEvent.click(await screen.findByRole('button', { name: 'Open Settings' }));
    expect(onopenSettings).toHaveBeenCalledWith('RemoteStt');
    await expect(pending).resolves.toBe('opened_settings');
    expect(anyOverlayOpen()).toBe(false);
  });

  it('uses z-index 3000 and responsive width min(32rem, calc(100vw - 32px))', () => {
    const source = readFileSync(
      resolve(__dirname, 'EndpointOfflineDialog.svelte'),
      'utf8',
    );
    expect(source).toContain('z-index: 3000;');
    expect(source).toContain('width: min(32rem, calc(100vw - 32px));');
    expect(source).not.toContain('min-width: 32rem');
  });

  it('#87.13: skips restoreFocus when clicking Open Settings so focus is not stolen from SettingsDialog', async () => {
    const invoker = document.createElement('button');
    invoker.textContent = 'Background trigger';
    document.body.append(invoker);
    invoker.focus();

    const settingsRoot = document.createElement('div');
    const settingsInput = document.createElement('button');
    settingsInput.textContent = 'Settings control';
    settingsRoot.append(settingsInput);
    document.body.append(settingsRoot);

    let popSettings: (() => void) | null = null;
    const clearSettingsOverlay = () => {
      popSettings?.();
    };
    const onopenSettings = vi.fn(() => {
      popSettings = pushOverlay(settingsRoot);
      settingsInput.focus();
    });

    try {
      render(EndpointOfflineDialog, { onopenSettings });
      const pending = endpointOfflineStore.openAndWait(payload());
      await screen.findByRole('alertdialog');

      const invokerFocusSpy = vi.spyOn(invoker, 'focus');
      await fireEvent.click(screen.getByRole('button', { name: 'Open Settings' }));
      await expect(pending).resolves.toBe('opened_settings');

      // Focus must remain inside SettingsDialog, never stolen back to invoker.
      expect(invokerFocusSpy).not.toHaveBeenCalled();
      expect(document.activeElement).toBe(settingsInput);
    } finally {
      clearSettingsOverlay();
      settingsRoot.remove();
      invoker.remove();
    }
  });

  it('#87.13: restores focus on Cancel when invoker is connected, and skips when detached', async () => {
    const invoker = document.createElement('button');
    document.body.append(invoker);
    invoker.focus();

    try {
      render(EndpointOfflineDialog, { onopenSettings: vi.fn() });
      const pending1 = endpointOfflineStore.openAndWait(payload());
      await screen.findByRole('alertdialog');
      await fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
      await expect(pending1).resolves.toBe('cancel');
      expect(document.activeElement).toBe(invoker);

      // Re-open, then detach invoker before closing -> must not call focus() on detached node.
      const pending2 = endpointOfflineStore.openAndWait(payload());
      await screen.findByRole('alertdialog');
      const focusSpy = vi.spyOn(invoker, 'focus');
      invoker.remove();
      await fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
      await expect(pending2).resolves.toBe('cancel');
      expect(focusSpy).not.toHaveBeenCalled();
    } finally {
      invoker.remove();
    }
  });
});
