// @vitest-environment jsdom
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor } from '@testing-library/svelte';

const h = vi.hoisted(() => ({
  invoke: vi.fn(),
  check: vi.fn(),
  toastError: vi.fn(),
  toastSuccess: vi.fn(),
}));

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => h.invoke(...args),
}));
vi.mock('@tauri-apps/plugin-updater', () => ({
  check: (...args: unknown[]) => h.check(...args),
}));
vi.mock('@tauri-apps/plugin-dialog', () => ({
  save: vi.fn(async () => null),
}));
vi.mock('../api/support', () => ({
  exportSupportBundle: vi.fn(async () => {}),
}));
vi.mock('../stores/toasts.svelte', () => ({
  toasts: {
    error: (...args: unknown[]) => h.toastError(...args),
    success: (...args: unknown[]) => h.toastSuccess(...args),
    add: vi.fn(),
    list: [],
    destroy: vi.fn(),
  },
}));
vi.mock('../stores/settings.svelte', () => ({
  settings: {
    state: {
      auto_update_check: false,
      tos_accepted_at: null,
    },
    updateField: vi.fn(async () => {}),
  },
}));

import { updater } from '../stores/updater.svelte';
import UpdateBanner from './UpdateBanner.svelte';
import About from './settings/About.svelte';

function stubPlatform(platform: string, userAgent: string) {
  Object.defineProperty(window.navigator, 'platform', { value: platform, configurable: true });
  Object.defineProperty(window.navigator, 'userAgent', { value: userAgent, configurable: true });
  Object.defineProperty(window.navigator, 'userAgentData', { value: undefined, configurable: true });
}

describe('UpdateBanner & About — Windows deferred-install UI', () => {
  beforeEach(async () => {
    vi.clearAllMocks();
    vi.stubGlobal('__APP_VERSION__', '0.99.0');
    await updater.resetForTest();
    h.invoke.mockResolvedValue(undefined);
    stubPlatform('Win32', 'Mozilla/5.0 (Windows NT 10.0; Win64; x64)');
    vi.spyOn(console, 'error').mockImplementation(() => {});
  });

  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it('UpdateBanner shows Install & Restart after Windows download and surfaces refusal without calling install()', async () => {
    const installSpy = vi.fn(async () => {});
    h.check.mockResolvedValueOnce({
      available: true,
      version: '1.0.0',
      download: vi.fn(async () => {}),
      install: installSpy,
      downloadAndInstall: vi.fn(),
      close: vi.fn(async () => {}),
    });

    await updater.downloadAndInstall();
    render(UpdateBanner);

    expect(screen.getByText(/Update ready to install/i)).toBeTruthy();
    const btn = screen.getByRole('button', { name: 'Install & Restart' });

    h.invoke.mockRejectedValueOnce({
      kind: 'InvalidInput',
      message: 'RESTART_REFUSED_RECORDING_ACTIVE: stop the recording first',
    });

    await fireEvent.click(btn);

    await waitFor(() => {
      expect(screen.getByText(/stop the recording first/i)).toBeTruthy();
    });
    expect(installSpy).not.toHaveBeenCalled();
    expect(h.toastError).toHaveBeenCalledTimes(1);
  });

  it('About keeps Windows Install & Restart reachable after banner dismissal ("Later")', async () => {
    const installSpy = vi.fn(async () => {});
    h.check.mockResolvedValueOnce({
      available: true,
      version: '1.0.0',
      download: vi.fn(async () => {}),
      install: installSpy,
      downloadAndInstall: vi.fn(),
      close: vi.fn(async () => {}),
    });

    await updater.downloadAndInstall();
    updater.dismiss();
    expect(updater.state).toBe('idle');

    render(About);

    expect(screen.getByText(/1\.0\.0 is ready — install & restart to finish/i)).toBeTruthy();
    const btn = screen.getByRole('button', { name: 'Install & Restart' });
    await fireEvent.click(btn);

    await waitFor(() => {
      expect(installSpy).toHaveBeenCalledTimes(1);
    });
    expect(h.invoke).toHaveBeenCalledWith('restart_app', {
      action: 'prepare_external_install',
    });
  });
});
