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
const { check } = await import('@tauri-apps/plugin-updater');
const { relaunch: pluginRelaunch } = await import('@tauri-apps/plugin-process');
const { updater, isWindowsPlatform, formatRestartError } = await import('./updater.svelte');
const { settings } = await import('./settings.svelte');

function stubPlatform(platform: string, userAgent: string, uaDataPlatform?: string) {
  Object.defineProperty(window.navigator, 'platform', {
    value: platform,
    configurable: true,
  });
  Object.defineProperty(window.navigator, 'userAgent', {
    value: userAgent,
    configurable: true,
  });
  Object.defineProperty(window.navigator, 'userAgentData', {
    value: uaDataPlatform !== undefined ? { platform: uaDataPlatform } : undefined,
    configurable: true,
  });
}

describe('UpdaterStore — relaunch', () => {
  beforeEach(async () => {
    vi.clearAllMocks();
    await updater.resetForTest();
    stubPlatform('MacIntel', 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)');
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
    stubPlatform('MacIntel', 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)');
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

describe('isWindowsPlatform', () => {
  it('detects Windows from platform, userAgent, or userAgentData without false-matching darwin', () => {
    stubPlatform('Win32', 'Mozilla/5.0 (Windows NT 10.0; Win64; x64)');
    expect(isWindowsPlatform()).toBe(true);

    stubPlatform('', 'Mozilla/5.0 (Windows NT 10.0)', 'Windows');
    expect(isWindowsPlatform()).toBe(true);

    // Regression pin: "darwin" ends in "win" and must NEVER match Windows.
    stubPlatform('', 'Mozilla/5.0 (darwin) AppleWebKit/537.36 jsdom/24.0.0');
    expect(isWindowsPlatform()).toBe(false);

    stubPlatform('MacIntel', 'Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0)');
    expect(isWindowsPlatform()).toBe(false);

    stubPlatform('Linux x86_64', 'Mozilla/5.0 (X11; Linux x86_64)');
    expect(isWindowsPlatform()).toBe(false);
  });
});

describe('UpdaterStore — Windows safe-shutdown updater flow', () => {
  beforeEach(async () => {
    vi.clearAllMocks();
    await updater.resetForTest();
    vi.mocked(invoke).mockResolvedValue(undefined);
    stubPlatform('Win32', 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36');
    const { toasts } = await import('./toasts.svelte');
    toasts.destroy();
  });

  it('downloads via update.download() first, then runs prepare_external_install strictly BEFORE update.install()', async () => {
    const order: string[] = [];
    const downloadAndInstallSpy = vi.fn(async () => {
      order.push('downloadAndInstall');
    });
    const downloadSpy = vi.fn(async (onEvent?: (e: unknown) => void) => {
      order.push('download');
      onEvent?.({ event: 'Started', data: { contentLength: 200 } });
      onEvent?.({ event: 'Progress', data: { chunkLength: 100 } });
      expect(updater.downloadProgress).toBe(50);
      onEvent?.({ event: 'Progress', data: { chunkLength: 100 } });
      onEvent?.({ event: 'Finished' });
    });
    const installSpy = vi.fn(async () => {
      order.push('install');
    });
    const closeSpy = vi.fn(async () => {});

    vi.mocked(check).mockResolvedValueOnce({
      available: true,
      version: '2.5.0',
      download: downloadSpy,
      install: installSpy,
      downloadAndInstall: downloadAndInstallSpy,
      close: closeSpy,
    } as never);

    vi.mocked(invoke).mockImplementation(async (cmd, args) => {
      order.push(`invoke:${String(cmd)}:${JSON.stringify(args ?? null)}`);
      return undefined;
    });

    // Step 1: Download only — must NOT invoke downloadAndInstall() or install() yet.
    await updater.downloadAndInstall();

    expect(downloadSpy).toHaveBeenCalledTimes(1);
    expect(downloadAndInstallSpy).not.toHaveBeenCalled();
    expect(installSpy).not.toHaveBeenCalled();
    expect(updater.downloadProgress).toBe(100);
    expect(updater.state).toBe('installed');
    expect(updater.pendingWindowsInstall).toBe(true);
    expect(updater.pendingRestart).toBe('2.5.0');

    // Step 2: User confirms Install & Restart -> safe shutdown runs BEFORE install().
    await updater.relaunch();

    expect(order).toEqual([
      'download',
      'invoke:restart_app:{"action":"prepare_external_install"}',
      'install',
      'invoke:restart_app:{"action":"abort_external_install"}',
    ]);
    expect(vi.mocked(pluginRelaunch)).not.toHaveBeenCalled();
    expect(updater.pendingRestart).toBeNull();
    expect(updater.pendingWindowsInstall).toBe(false);
    expect(updater.relaunching).toBe(false);
  });

  it('aborts BEFORE update.install() when prepare_external_install refuses (recording / export / dirty draft) and allows retry without re-downloading', async () => {
    const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    const { toasts } = await import('./toasts.svelte');

    const downloadSpy = vi.fn(async () => {});
    const installSpy = vi.fn(async () => {});
    const closeSpy = vi.fn(async () => {});

    vi.mocked(check).mockResolvedValueOnce({
      available: true,
      version: '2.5.0',
      download: downloadSpy,
      install: installSpy,
      downloadAndInstall: vi.fn(),
      close: closeSpy,
    } as never);

    await updater.downloadAndInstall();
    expect(downloadSpy).toHaveBeenCalledTimes(1);

    // 1. Active recording refusal
    vi.mocked(invoke).mockRejectedValueOnce({
      kind: 'InvalidInput',
      message: 'RESTART_REFUSED_RECORDING_ACTIVE: stop the recording first',
    });
    await updater.relaunch();
    expect(installSpy).not.toHaveBeenCalled();
    expect(vi.mocked(invoke)).toHaveBeenCalledTimes(1);
    expect(vi.mocked(invoke)).toHaveBeenCalledWith('restart_app', {
      action: 'prepare_external_install',
    });
    expect(updater.restartError).toContain('stop the recording first');
    expect(updater.pendingWindowsInstall).toBe(true);
    expect(updater.pendingRestart).toBe('2.5.0');
    expect(updater.relaunching).toBe(false);
    expect(toasts.list.length).toBe(1);

    // 2. File export in flight refusal
    vi.mocked(invoke).mockRejectedValueOnce({
      kind: 'InvalidInput',
      message: 'EDIT_FRONTIER_REFUSED: file export still writing',
    });
    await updater.relaunch();
    expect(installSpy).not.toHaveBeenCalled();
    expect(updater.restartError).toContain('file export is still writing');
    expect(updater.pendingWindowsInstall).toBe(true);
    expect(updater.pendingRestart).toBe('2.5.0');

    // 3. Unpersisted generated retry draft refusal
    vi.mocked(invoke).mockRejectedValueOnce({
      kind: 'InvalidInput',
      message: 'RESTART_REFUSED_RETRY_DRAFTS_UNPERSISTED (1 retry draft(s) remain)',
    });
    await updater.relaunch();
    expect(installSpy).not.toHaveBeenCalled();
    expect(updater.restartError).toContain('Retry Save Draft');

    // 4. Dismiss ("Later") + intervening checkForUpdate() must NOT drop the downloaded installer.
    updater.dismiss();
    expect(updater.state).toBe('idle');
    expect(updater.pendingWindowsInstall).toBe(true);
    expect(updater.pendingRestart).toBe('2.5.0');

    const checkCloseSpy = vi.fn(async () => {});
    vi.mocked(check).mockResolvedValueOnce({
      available: true,
      version: '2.5.0',
      close: checkCloseSpy,
    } as never);
    await updater.checkForUpdate();
    expect(checkCloseSpy).toHaveBeenCalledTimes(1);
    expect(updater.state).toBe('installed');
    expect(updater.pendingWindowsInstall).toBe(true);
    expect(updater.pendingRestart).toBe('2.5.0');

    // 5. Once blockers clear, retry succeeds WITHOUT re-downloading!
    vi.mocked(invoke).mockResolvedValueOnce(undefined);
    await updater.relaunch();
    expect(downloadSpy).toHaveBeenCalledTimes(1);
    expect(installSpy).toHaveBeenCalledTimes(1);
    expect(updater.pendingRestart).toBeNull();
    expect(updater.pendingWindowsInstall).toBe(false);

    errorSpy.mockRestore();
    toasts.destroy();
  });

  it('recovers cleanly via abort_external_install when update.install() fails (e.g. UAC cancelled) and stays retryable', async () => {
    const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    const { toasts } = await import('./toasts.svelte');

    const downloadSpy = vi.fn(async () => {});
    const installSpy = vi
      .fn()
      .mockRejectedValueOnce(new Error('ShellExecuteW failed: user cancelled UAC'))
      .mockResolvedValueOnce(undefined);

    vi.mocked(check).mockResolvedValueOnce({
      available: true,
      version: '2.5.0',
      download: downloadSpy,
      install: installSpy,
      downloadAndInstall: vi.fn(),
      close: vi.fn(async () => {}),
    } as never);

    await updater.downloadAndInstall();

    const invokeCalls: Array<[string, unknown]> = [];
    vi.mocked(invoke).mockImplementation(async (cmd, args) => {
      invokeCalls.push([String(cmd), args]);
      return undefined;
    });

    // First attempt: prepare succeeds, install() throws -> abort_external_install MUST run.
    await updater.relaunch();

    expect(invokeCalls).toEqual([
      ['restart_app', { action: 'prepare_external_install' }],
      ['restart_app', { action: 'abort_external_install' }],
    ]);
    expect(updater.relaunching).toBe(false);
    expect(updater.state).toBe('installed');
    expect(updater.pendingWindowsInstall).toBe(true);
    expect(updater.pendingRestart).toBe('2.5.0');
    expect(updater.restartError).toContain('Could not launch the update installer');
    expect(updater.restartError).toContain('user cancelled UAC');
    expect(toasts.list.length).toBe(1);
    expect(toasts.list[0].type).toBe('error');

    // Second attempt: retries prepare -> install cleanly without re-downloading.
    // Because the mock `install()` resolves without exiting, `abort_external_install`
    // also runs afterward to ensure the backend lease is never left wedged.
    invokeCalls.length = 0;
    await updater.relaunch();

    expect(invokeCalls).toEqual([
      ['restart_app', { action: 'prepare_external_install' }],
      ['restart_app', { action: 'abort_external_install' }],
    ]);
    expect(downloadSpy).toHaveBeenCalledTimes(1);
    expect(installSpy).toHaveBeenCalledTimes(2);
    expect(updater.pendingRestart).toBeNull();
    expect(updater.pendingWindowsInstall).toBe(false);
    expect(updater.relaunching).toBe(false);

    errorSpy.mockRestore();
    toasts.destroy();
  });

  it('retries abort_external_install once and surfaces rollback error if both attempts fail after install() failure', async () => {
    const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    const { toasts } = await import('./toasts.svelte');

    vi.mocked(check).mockResolvedValueOnce({
      available: true,
      version: '2.5.0',
      download: vi.fn(async () => {}),
      install: vi.fn(async () => {
        throw new Error('installer failed');
      }),
      downloadAndInstall: vi.fn(),
      close: vi.fn(async () => {}),
    } as never);

    await updater.downloadAndInstall();

    vi.mocked(invoke)
      .mockResolvedValueOnce(undefined) // prepare_external_install
      .mockRejectedValueOnce(new Error('ipc transient failure 1')) // abort attempt 1
      .mockRejectedValueOnce(new Error('ipc transient failure 2')); // abort attempt 2

    await expect(updater.relaunch()).resolves.toBeUndefined();
    expect(updater.relaunching).toBe(false);
    expect(updater.state).toBe('installed');
    expect(updater.restartError).toContain('installer failed');
    expect(updater.restartError).toContain('Shutdown rollback also failed');
    expect(updater.restartError).toContain('ipc transient failure 2');
    expect(toasts.list.some((t) => t.message.includes('Shutdown rollback also failed'))).toBe(true);

    // A single transient abort error recovers cleanly on retry without surfacing rollback failure.
    toasts.destroy();
    vi.mocked(invoke)
      .mockResolvedValueOnce(undefined) // prepare_external_install
      .mockRejectedValueOnce(new Error('transient hiccup')) // abort attempt 1
      .mockResolvedValueOnce(undefined); // abort attempt 2 succeeds

    await expect(updater.relaunch()).resolves.toBeUndefined();
    expect(updater.restartError).toContain('installer failed');
    expect(updater.restartError).not.toContain('Shutdown rollback also failed');

    errorSpy.mockRestore();
    toasts.destroy();
  });

  it('aborts prepared external install and surfaces failure if non-exiting install() rollback fails (#138.1)', async () => {
    const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    const { toasts } = await import('./toasts.svelte');

    vi.mocked(check).mockResolvedValueOnce({
      available: true,
      version: '2.5.0',
      download: vi.fn(async () => {}),
      install: vi.fn(async () => {}), // resolves without exiting process
      downloadAndInstall: vi.fn(),
      close: vi.fn(async () => {}),
    } as never);

    await updater.downloadAndInstall();

    vi.mocked(invoke)
      .mockResolvedValueOnce(undefined) // prepare_external_install
      .mockRejectedValueOnce(new Error('rollback failed 1'))
      .mockRejectedValueOnce(new Error('rollback failed 2'));

    await expect(updater.relaunch()).resolves.toBeUndefined();
    expect(updater.pendingRestart).toBeNull();
    expect(updater.pendingWindowsInstall).toBe(false);
    expect(updater.restartError).toContain('shutdown rollback failed');
    expect(updater.restartError).toContain('rollback failed 2');
    expect(toasts.list.some((t) => t.message.includes('shutdown rollback failed'))).toBe(true);

    errorSpy.mockRestore();
    toasts.destroy();
  });

  it('matches Tauri 2 BadResourceId string ("The resource id N is invalid.") and preserves availableVersion (#138.5 + #138.6)', async () => {
    const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    const { toasts } = await import('./toasts.svelte');
    const closeSpy = vi.fn(async () => {});

    vi.mocked(check).mockResolvedValueOnce({
      available: true,
      version: '2.5.0',
      download: vi.fn(async () => {}),
      install: vi.fn(async () => {
        throw new Error('The resource id 42 is invalid.');
      }),
      downloadAndInstall: vi.fn(),
      close: closeSpy,
    } as never);

    await updater.downloadAndInstall();

    // Simulate an intervening offline checkForUpdate() that nulls `availableVersion`
    // while `pendingRestart` still holds `'2.5.0'`.
    vi.mocked(check).mockRejectedValueOnce(new Error('offline'));
    await updater.checkForUpdate();
    expect(updater.availableVersion).toBeNull();
    expect(updater.pendingRestart).toBe('2.5.0');

    await updater.relaunch();

    expect(vi.mocked(invoke)).toHaveBeenCalledWith('restart_app', {
      action: 'abort_external_install',
    });
    expect(closeSpy).toHaveBeenCalledTimes(1);
    expect(updater.pendingWindowsInstall).toBe(false);
    expect(updater.pendingRestart).toBeNull();
    expect(updater.availableVersion).toBe('2.5.0');
    expect(updater.state).toBe('available');
    expect(toasts.list.some((t) => t.message.includes('download the update again'))).toBe(true);

    // If neither `availableVersion` nor `pendingRestart` has a version, fall
    // back to `'idle'` so UI never renders "FerriScribe null is available".
    await updater.resetForTest();
    toasts.destroy();
    vi.mocked(check).mockResolvedValueOnce({
      available: true,
      version: '',
      download: vi.fn(async () => {}),
      install: vi.fn(async () => {
        throw new Error('The resource id 7 is invalid.');
      }),
      downloadAndInstall: vi.fn(),
      close: vi.fn(async () => {}),
    } as never);
    await updater.downloadAndInstall();
    updater.availableVersion = null;
    updater.pendingRestart = null;
    await updater.relaunch();
    expect(updater.availableVersion).toBeNull();
    expect(updater.state).toBe('idle');

    errorSpy.mockRestore();
    toasts.destroy();
  });

  it('resets back to available for re-download if downloaded resource expired before install()', async () => {
    const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    const { toasts } = await import('./toasts.svelte');
    const closeSpy = vi.fn(async () => {});

    vi.mocked(check).mockResolvedValueOnce({
      available: true,
      version: '2.5.0',
      download: vi.fn(async () => {}),
      install: vi.fn(async () => {
        throw new Error('Update.install called before Update.download');
      }),
      downloadAndInstall: vi.fn(),
      close: closeSpy,
    } as never);

    await updater.downloadAndInstall();
    await updater.relaunch();

    expect(vi.mocked(invoke)).toHaveBeenCalledWith('restart_app', {
      action: 'abort_external_install',
    });
    expect(closeSpy).toHaveBeenCalledTimes(1);
    expect(updater.pendingWindowsInstall).toBe(false);
    expect(updater.pendingRestart).toBeNull();
    expect(updater.state).toBe('available');
    expect(toasts.list.some((t) => t.message.includes('download the update again'))).toBe(true);

    errorSpy.mockRestore();
    toasts.destroy();
  });

  it('dedupes concurrent relaunch() calls while Windows safe shutdown is in flight', async () => {
    let resolvePrepare!: () => void;
    const preparePromise = new Promise<void>((resolve) => {
      resolvePrepare = resolve;
    });
    const installSpy = vi.fn(async () => {});

    vi.mocked(check).mockResolvedValueOnce({
      available: true,
      version: '2.5.0',
      download: vi.fn(async () => {}),
      install: installSpy,
      downloadAndInstall: vi.fn(),
      close: vi.fn(async () => {}),
    } as never);

    await updater.downloadAndInstall();

    vi.mocked(invoke).mockImplementationOnce(() => preparePromise as Promise<unknown>);

    const first = updater.relaunch();
    expect(updater.relaunching).toBe(true);
    // Second click while first is in flight must be ignored.
    const second = updater.relaunch();
    resolvePrepare();
    await Promise.all([first, second]);

    // First call triggers prepare_external_install (+ post-install abort on
    // non-exiting mock); second click is ignored so prepare runs exactly once.
    expect(
      vi.mocked(invoke).mock.calls.filter(
        ([cmd, arg]) =>
          cmd === 'restart_app' &&
          (arg as { action?: string } | undefined)?.action === 'prepare_external_install',
      ),
    ).toHaveLength(1);
    expect(installSpy).toHaveBeenCalledTimes(1);
    expect(updater.relaunching).toBe(false);
  });

  it('keeps macOS and Linux downloadAndInstall() + restart_app flow unchanged', async () => {
    for (const [platform, ua] of [
      ['MacIntel', 'Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0)'],
      ['Linux x86_64', 'Mozilla/5.0 (X11; Linux x86_64)'],
    ]) {
      await updater.resetForTest();
      vi.clearAllMocks();
      vi.mocked(invoke).mockResolvedValue(undefined);
      stubPlatform(platform, ua);

      const downloadSpy = vi.fn(async () => {});
      const installSpy = vi.fn(async () => {});
      const downloadAndInstallSpy = vi.fn(async (onEvent?: (e: unknown) => void) => {
        onEvent?.({ event: 'Started', data: { contentLength: 100 } });
        onEvent?.({ event: 'Progress', data: { chunkLength: 100 } });
        onEvent?.({ event: 'Finished' });
      });

      vi.mocked(check).mockResolvedValueOnce({
        available: true,
        version: '3.0.0',
        download: downloadSpy,
        install: installSpy,
        downloadAndInstall: downloadAndInstallSpy,
        close: vi.fn(async () => {}),
      } as never);

      await updater.downloadAndInstall();

      expect(downloadAndInstallSpy).toHaveBeenCalledTimes(1);
      expect(downloadSpy).not.toHaveBeenCalled();
      expect(installSpy).not.toHaveBeenCalled();
      expect(updater.state).toBe('installed');
      expect(updater.pendingWindowsInstall).toBe(false);
      expect(updater.pendingRestart).toBe('3.0.0');

      await updater.relaunch();
      expect(vi.mocked(invoke)).toHaveBeenCalledWith('restart_app');
      expect(updater.pendingRestart).toBeNull();
    }
  });

  it('formatRestartError maps EDIT_FRONTIER_REFUSED and EDIT_FRONTIER_BUSY cleanly', () => {
    expect(
      formatRestartError({
        kind: 'InvalidInput',
        message: 'EDIT_FRONTIER_REFUSED: file export still writing',
      }),
    ).toContain('file export is still writing');
    expect(
      formatRestartError({
        kind: 'InvalidInput',
        message: 'EDIT_FRONTIER_REFUSED: edits retained; save/reconcile then retry',
      }),
    ).toContain('pending edits could not be saved yet');
    expect(
      formatRestartError({
        kind: 'InvalidInput',
        message: 'EDIT_FRONTIER_BUSY: exit already settling',
      }),
    ).toContain('already in progress');
  });

  it('formatRestartError maps both Trash purge-in-flight refusal strings cleanly', () => {
    const expected =
      'Restart paused — a permanent Trash purge is still finishing. Wait for it to finish, then try again.';

    expect(
      formatRestartError({
        kind: 'InvalidInput',
        message: 'RESTART_REFUSED_PURGE_IN_FLIGHT: wait for the Trash purge to finish',
      }),
    ).toBe(expected);

    expect(
      formatRestartError({
        kind: 'InvalidInput',
        message: 'EDIT_FRONTIER_REFUSED: trash purge still in progress',
      }),
    ).toBe(expected);
  });
});
