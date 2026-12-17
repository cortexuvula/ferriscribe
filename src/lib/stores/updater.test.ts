// @vitest-environment jsdom
import { describe, it, expect, beforeEach, vi } from 'vitest';

// Mock the Tauri updater + process plugins, and the invoke bridge the
// crash-safe relaunch rides.
vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(async () => undefined),
}));
vi.mock('@tauri-apps/plugin-updater', () => ({
  check: vi.fn(async () => ({ available: false, version: '', downloadAndInstall: vi.fn() })),
}));
vi.mock('@tauri-apps/plugin-process', () => ({
  relaunch: vi.fn(async () => {}),
}));

// Import AFTER mocks are registered.
const { invoke } = await import('@tauri-apps/api/core');
const { relaunch: pluginRelaunch } = await import('@tauri-apps/plugin-process');
const { updater } = await import('./updater.svelte');
const { settings } = await import('./settings.svelte');

describe('UpdaterStore — relaunch', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(invoke).mockResolvedValue(undefined);
  });

  it('relaunch() rides the backend restart_app command — never the plugin relaunch', async () => {
    // The plugin's relaunch ends in std::process::exit(0), whose C++
    // static-destructor run aborts on this app (ONNX Runtime /
    // kaldi-native-fbank teardown — SIGABRT on every update relaunch before
    // the fix; see src-tauri/src/commands/restart.rs).
    await updater.relaunch();
    expect(vi.mocked(invoke)).toHaveBeenCalledWith('restart_app');
    expect(vi.mocked(pluginRelaunch)).not.toHaveBeenCalled();
  });

  it('relaunch() surfaces refusals via clinician-friendly restartError and toast (not console-only or [object Object])', async () => {
    // Structured Rust AppError object (the real shape Tauri rejects with)
    // must be formatted cleanly and mapped to clinician guidance.
    vi.mocked(invoke).mockRejectedValue({
      kind: 'Other',
      message: 'RESTART_REFUSED_RECORDING_ACTIVE: stop the recording first',
    });
    const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});

    updater.state = 'installed';
    updater.pendingRestart = '99.0.0';
    await expect(updater.relaunch()).resolves.toBeUndefined();
    expect(updater.state).toBe('installed');
    expect(updater.restartError).toContain('stop the recording first');
    expect(updater.restartError).not.toContain('[object Object]');
    // pendingRestart survives a refusal — the update is installed, only
    // the restart command failed.
    expect(updater.pendingRestart).toBe('99.0.0');

    const { toasts } = await import('./toasts.svelte');
    expect(toasts.list.length).toBe(1);
    expect(toasts.list[0].type).toBe('error');
    expect(toasts.list[0].message).toContain('stop the recording first');

    errorSpy.mockRestore();
    toasts.destroy();
  });

  it('relaunch() translates RESTART_REFUSED_SAVE_FAILED and RESTART_REFUSED_RETRY_DRAFTS_UNPERSISTED AppErrors', async () => {
    const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    const { toasts } = await import('./toasts.svelte');
    toasts.destroy();

    vi.mocked(invoke).mockRejectedValueOnce({
      kind: 'Other',
      message: 'RESTART_REFUSED_SAVE_FAILED: flush timed out',
    });
    updater.state = 'installed';
    await updater.relaunch();
    expect(updater.restartError).toContain('pending edit could not be saved');
    expect(updater.restartError).not.toContain('[object Object]');

    vi.mocked(invoke).mockRejectedValueOnce({
      kind: 'Other',
      message: 'RESTART_REFUSED_RETRY_DRAFTS_UNPERSISTED: 1 draft held',
    });
    await updater.relaunch();
    expect(updater.restartError).toContain('Retry Save Draft');
    expect(updater.restartError).not.toContain('[object Object]');

    errorSpy.mockRestore();
    toasts.destroy();
  });

  it('relaunch() surfaces non-refusal AppError objects cleanly without [object Object]', async () => {
    vi.mocked(invoke).mockRejectedValue({
      kind: 'Io',
      message: 'failed to restart the app',
    });
    const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});

    updater.state = 'installed';
    await expect(updater.relaunch()).resolves.toBeUndefined();
    expect(updater.state).toBe('installed');
    expect(updater.restartError).toContain('Could not restart automatically');
    expect(updater.restartError).toContain('failed to restart the app');
    expect(updater.restartError).not.toContain('[object Object]');

    const { toasts } = await import('./toasts.svelte');
    expect(toasts.list.length).toBeGreaterThan(0);
    expect(toasts.list[toasts.list.length - 1].type).toBe('error');

    errorSpy.mockRestore();
    toasts.destroy();
  });
});

describe('UpdaterStore — dismiss', () => {
  beforeEach(() => {
    updater.state = 'available';
    updater.availableVersion = '99.0.0';
    vi.clearAllMocks();
  });

  it('dismiss() resets state to idle', () => {
    updater.dismiss();
    expect(updater.state).toBe('idle');
  });

  it('dismiss() does nothing while downloading', () => {
    updater.state = 'downloading';
    updater.dismiss();
    expect(updater.state).toBe('downloading');
  });
});

describe('UpdaterStore — stopAutoCheck', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it('stopAutoCheck() is safe to call when no interval is set', () => {
    // Should not throw.
    updater.stopAutoCheck();
    expect(true).toBe(true);
  });

  it('stopAutoCheck() called twice is safe', () => {
    updater.stopAutoCheck();
    updater.stopAutoCheck();
    expect(true).toBe(true);
  });
});

describe('UpdaterStore — startAutoCheck gating', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    settings.loaded = true;
    // Reset singleton state — prior describe blocks may have left it non-idle.
    updater.state = 'idle';
    updater.availableVersion = null;
    updater.errorMessage = null;
    updater.lastCheckedAt = null;
    updater.downloadProgress = 0;
    updater.pendingRestart = null;
    updater.restartError = null;
    updater.stopAutoCheck();
  });

  it('startAutoCheck() does nothing when auto_update_check is false', async () => {
    settings.state.auto_update_check = false;
    updater.startAutoCheck();
    // Give the immediate check a tick to fire (it should be skipped).
    await new Promise((r) => setTimeout(r, 50));
    expect(updater.state).toBe('idle');
  });

  it('startAutoCheck() triggers an immediate check when auto_update_check is true', async () => {
    settings.state.auto_update_check = true;
    updater.startAutoCheck();
    // The mock check() returns { available: false }, so state goes checking -> idle.
    await vi.waitFor(() => {
      expect(updater.state).toBe('idle');
    });
    expect(updater.lastCheckedAt).not.toBeNull();
    updater.stopAutoCheck();
  });
});

describe('UpdaterStore — pendingRestart (restart obligation survives)', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    updater.state = 'idle';
    updater.availableVersion = null;
    updater.errorMessage = null;
    updater.lastCheckedAt = null;
    updater.downloadProgress = 0;
    updater.pendingRestart = null;
    updater.stopAutoCheck();
  });

  it('refusal → Later → check → Settings restart still available', async () => {
    // Install completes, restart is refused, user hits "Later", an
    // auto-check intervenes — the restart obligation must survive all of
    // it and remain restartable from Settings → About.
    updater.state = 'installed';
    updater.availableVersion = '99.0.0';
    updater.pendingRestart = '99.0.0';

    // Refused restart: pendingRestart must NOT clear. The merged
    // contract catches the error (sets restartError + toast) rather
    // than throwing, so assert resolves + state preserved.
    vi.mocked(invoke).mockRejectedValue({
      kind: 'Other',
      message: 'RESTART_REFUSED_RECORDING_ACTIVE: stop the recording first',
    });
    const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    await expect(updater.relaunch()).resolves.toBeUndefined();
    expect(updater.pendingRestart).toBe('99.0.0');
    expect(updater.restartError).toContain('stop the recording first');
    errorSpy.mockRestore();

    // "Later" dismisses the banner…
    updater.dismiss();
    expect(updater.state).toBe('idle');
    // …but the obligation survives.
    expect(updater.pendingRestart).toBe('99.0.0');

    // An intervening auto-check (endpoint still reports the version — and
    // even one that reports nothing new) must not clobber it.
    await updater.checkForUpdate();
    expect(updater.pendingRestart).toBe('99.0.0');
    expect(updater.state).toBe('installed');

    // Settings → About path: a successful restart clears it.
    vi.mocked(invoke).mockResolvedValue(undefined);
    await updater.relaunch();
    expect(updater.pendingRestart).toBeNull();
  });

  it('pendingRestart set only on successful install', async () => {
    // downloadAndInstall failing (e.g. signature failure) must not create
    // a phantom restart obligation.
    const { check } = await import('@tauri-apps/plugin-updater');
    vi.mocked(check).mockResolvedValueOnce({
      available: true,
      version: '99.0.0',
      downloadAndInstall: vi.fn(async () => {
        throw new Error('invalid signature');
      }),
    } as never);
    await updater.downloadAndInstall();
    expect(updater.state).toBe('error');
    expect(updater.pendingRestart).toBeNull();
  });
});
