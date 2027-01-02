import { check, type DownloadEvent, type Update } from '@tauri-apps/plugin-updater';
import { invoke } from '@tauri-apps/api/core';
import { settings } from './settings.svelte';
import { toasts } from './toasts.svelte';
import { formatError } from '../types/errors';

/** Detect Windows where `tauri-plugin-updater`'s `install()` /
 *  `downloadAndInstall()` launches the NSIS/MSI installer and immediately
 *  exits the running process, bypassing `restart_app`'s coordinated
 *  safe-shutdown barrier unless download and install are separated.
 *  Uses word-boundary matching so `"darwin"` never false-positives on `"win"`. */
export function isWindowsPlatform(): boolean {
  if (typeof navigator === 'undefined') return false;
  const uaDataPlatform = (
    navigator as Navigator & { userAgentData?: { platform?: string } }
  ).userAgentData?.platform;
  const combined =
    `${uaDataPlatform ?? ''} ${navigator.platform ?? ''} ${navigator.userAgent ?? ''}`.toLowerCase();
  return /\bwin(dows|32|64)?\b/.test(combined) || combined.includes('windows');
}

/** Map backend `restart_app` errors (structured Rust `AppError` or plain
 *  `Error`/string) to clinician-actionable guidance. */
export function formatRestartError(
  err: unknown,
  options?: { stage?: 'restart' | 'install' },
): string {
  const raw = formatError(err);
  if (raw.includes('RESTART_REFUSED_RECORDING_ACTIVE')) {
    return 'Restart paused — stop the recording first, then tap Restart now. Your recording is safe.';
  }
  if (raw.includes('RESTART_REFUSED_SAVE_FAILED')) {
    return 'Restart paused — a pending edit could not be saved. Check the editor for a save error, then tap Restart now.';
  }
  if (raw.includes('RESTART_REFUSED_RETRY_DRAFTS_UNPERSISTED')) {
    return 'Restart paused — generated drafts are still waiting to be saved. Use Retry Save Draft, then tap Restart now.';
  }
  if (raw.includes('EDIT_FRONTIER_REFUSED: file export still writing')) {
    return 'Restart paused — a file export is still writing. Wait for it to finish, then try again.';
  }
  if (raw.includes('EDIT_FRONTIER_REFUSED: recording/export active')) {
    return 'Restart paused — a recording or file export is still active. Finish it first, then try again.';
  }
  if (
    raw.includes('RESTART_REFUSED_PURGE_IN_FLIGHT') ||
    raw.includes('EDIT_FRONTIER_REFUSED: trash purge still in progress')
  ) {
    return 'Restart paused — a permanent Trash purge is still finishing. Wait for it to finish, then try again.';
  }
  if (raw.includes('EDIT_FRONTIER_REFUSED')) {
    return 'Restart paused — pending edits could not be saved yet. Check the editor, save your work, then try again.';
  }
  if (raw.includes('EDIT_FRONTIER_BUSY')) {
    return 'Restart paused — another shutdown or restart is already in progress. Try again in a moment.';
  }
  if (options?.stage === 'install') {
    return `Could not launch the update installer: ${raw}. The update is still downloaded — try again when ready.`;
  }
  return `Could not restart automatically: ${raw}. Please save your work and restart FerriScribe manually.`;
}

/// How often to auto-check for updates while the app is running.
const CHECK_INTERVAL_MS = 12 * 60 * 60 * 1000; // 12 hours

type UpdateState = 'idle' | 'checking' | 'available' | 'downloading' | 'installed' | 'error';

class UpdaterStore {
  state = $state<UpdateState>('idle');
  availableVersion = $state<string | null>(null);
  downloadProgress = $state<number>(0);
  errorMessage = $state<string | null>(null);
  /// Set when `relaunch()` fails — the update is installed (or downloaded on
  /// Windows) but the restart/install step itself refused or errored. The UI
  /// surfaces this inline and via a toast so the user is never left staring
  /// at a dead "Restart now" / "Install & Restart" button.
  restartError = $state<string | null>(null);
  lastCheckedAt = $state<Date | null>(null);
  /// An update has been downloaded/installed and is awaiting restart/apply —
  /// including across a refused restart. This is SEPARATE from `state` (banner
  /// visibility): "Later" after download/install dismisses the banner without
  /// losing the restart obligation, and an intervening auto-check (which finds
  /// the still-pending version) must not clobber it. Cleared only by a
  /// successful relaunch/install.
  pendingRestart = $state<string | null>(null);
  /// True on Windows when the installer package has been downloaded & verified
  /// via `update.download()` and is waiting to run safe shutdown +
  /// `update.install()` on user confirmation (`relaunch()`).
  pendingWindowsInstall = $state<boolean>(false);
  /// True while `relaunch()` (safe shutdown + restart or Windows installer
  /// launch) is in flight, preventing duplicate concurrent clicks.
  relaunching = $state<boolean>(false);

  private intervalId: ReturnType<typeof setInterval> | null = null;
  /// Downloaded `Update` handle held on Windows between `update.download()`
  /// and `update.install()` so the clinician can run safe shutdown first and
  /// retry without re-downloading if shutdown is refused or UAC is cancelled.
  private downloadedUpdate: Update | null = null;

  private async releaseDownloadedUpdate(): Promise<void> {
    const prev = this.downloadedUpdate;
    this.downloadedUpdate = null;
    this.pendingWindowsInstall = false;
    if (prev && typeof prev.close === 'function') {
      await prev.close().catch(() => {});
    }
  }

  /// Roll back a prepared Windows external-install `ClosingLease` on the
  /// backend, retrying once on transient IPC failure. Returns `null` when
  /// rollback succeeded, or the formatted error string if both attempts failed
  /// so the caller can surface recovery guidance instead of silently wedging.
  private async abortPreparedExternalInstall(): Promise<string | null> {
    let lastErr: unknown = null;
    for (let attempt = 0; attempt < 2; attempt++) {
      try {
        await invoke('restart_app', { action: 'abort_external_install' });
        return null;
      } catch (err) {
        lastErr = err;
      }
    }
    console.error('Failed to abort prepared external install:', lastErr);
    return formatError(lastErr);
  }

  /// @internal Reset transient downloaded-update state (for unit tests).
  async resetForTest(): Promise<void> {
    this.stopAutoCheck();
    await this.releaseDownloadedUpdate();
    this.state = 'idle';
    this.availableVersion = null;
    this.downloadProgress = 0;
    this.errorMessage = null;
    this.restartError = null;
    this.lastCheckedAt = null;
    this.pendingRestart = null;
    this.relaunching = false;
  }

  /// Check GitHub Releases for a newer version. Safe to call regardless of the
  /// `auto_update_check` setting (manual check is always available). Sets
  /// `state` to `available` if a newer version exists, or back to `idle` if
  /// up-to-date. Errors set `state = 'error'` with a message.
  async checkForUpdate(): Promise<void> {
    if (this.state === 'checking' || this.state === 'downloading' || this.relaunching) return;
    this.state = 'checking';
    this.errorMessage = null;
    try {
      const update = await check();
      this.lastCheckedAt = new Date();
      try {
        if (update?.available) {
          this.availableVersion = update.version;
          // If an update is already installed/downloaded-but-not-restarted,
          // "available" means the pending one — surface the restart, not a
          // re-download.
          this.state = this.pendingRestart !== null ? 'installed' : 'available';
        } else {
          this.availableVersion = null;
          // No update available per the endpoint, but one is already
          // installed/downloaded and un-restarted: the obligation stands.
          this.state = this.pendingRestart !== null ? 'installed' : 'idle';
        }
      } finally {
        if (update && typeof update.close === 'function') {
          await update.close().catch(() => {});
        }
      }
    } catch (e) {
      this.availableVersion = null;
      this.state = 'error';
      const raw = formatError(e);
      // Common transient error: the release was published (latest.json
      // exists) but not all platform assets are uploaded yet. The user
      // checked for updates during the ~5-15 minute release build window.
      if (raw.includes('fallback platforms') || raw.includes('were found in the response')) {
        this.errorMessage = 'Update assets are still being built. Please try again in a few minutes.';
      } else {
        this.errorMessage = 'Could not check for updates. You may be offline or the update server is unavailable.';
      }
    }
  }

  /// Download + verify signature (+ install on macOS/Linux). Called when the
  /// user clicks "Download & Install" on the banner or Settings → About.
  ///
  /// - **macOS / Linux:** `update.downloadAndInstall()` stages the new bundle
  ///   or AppImage and returns without exiting; the user then triggers
  ///   `relaunch()` → `restart_app` (which runs `prepare_restart`).
  /// - **Windows:** `update.downloadAndInstall()` launches the NSIS/MSI
  ///   installer and IMMEDIATELY calls `std::process::exit(0)`, bypassing
  ///   safe shutdown! Instead, we call `update.download()` here (which
  ///   downloads + verifies the signature while keeping the app usable), hold
  ///   the downloaded `Update` handle, and transition to `'installed'`
  ///   (`pendingWindowsInstall = true`) so `relaunch()` runs the safe-shutdown
  ///   barrier (`prepare_external_install`) BEFORE invoking `update.install()`.
  async downloadAndInstall(): Promise<void> {
    if (this.state === 'downloading' || this.relaunching) return;
    this.state = 'downloading';
    this.downloadProgress = 0;
    this.errorMessage = null;
    this.restartError = null;
    let update: Update | null = null;
    let keepUpdateHandle = false;
    try {
      update = await check();
      if (!update?.available) {
        this.state = this.pendingRestart !== null ? 'installed' : 'idle';
        return;
      }
      const version = update.version || this.availableVersion;
      if (update.version) {
        this.availableVersion = update.version;
      }
      let totalContentLength = 0;
      let downloaded = 0;
      const onProgress = (event: DownloadEvent) => {
        switch (event.event) {
          case 'Started':
            totalContentLength = event.data.contentLength ?? 0;
            break;
          case 'Progress':
            downloaded += event.data.chunkLength;
            this.downloadProgress = totalContentLength > 0
              ? Math.round((downloaded / totalContentLength) * 100)
              : 0;
            break;
          case 'Finished':
            this.downloadProgress = 100;
            break;
        }
      };

      if (isWindowsPlatform()) {
        await update.download(onProgress);
        await this.releaseDownloadedUpdate();
        this.downloadedUpdate = update;
        this.pendingWindowsInstall = true;
        keepUpdateHandle = true;
      } else {
        await update.downloadAndInstall(onProgress);
        await this.releaseDownloadedUpdate();
      }

      this.state = 'installed';
      // Track the pending restart independently of banner visibility —
      // see the field doc. Survives dismiss() and intervening checks.
      this.pendingRestart = version;
    } catch (e) {
      this.state = 'error';
      const raw = formatError(e);
      if (raw.includes('fallback platforms') || raw.includes('were found in the response')) {
        this.errorMessage = `Update assets are still uploading. Please try again in a few minutes.`;
      } else {
        this.errorMessage = raw;
      }
    } finally {
      if (!keepUpdateHandle && update && typeof update.close === 'function') {
        await update.close().catch(() => {});
      }
    }
  }

  /// Apply and relaunch the app after a successful download/install.
  ///
  /// - **macOS / Linux:** Uses the backend's `restart_app` — NOT the
  ///   plugin-process `relaunch()` (which calls `std::process::exit(0)` without
  ///   coordinated shutdown or re-arming the ORT/knf atexit guard).
  /// - **Windows (`downloadedUpdate` held):** Runs the backend's coordinated
  ///   safe-shutdown barrier FIRST via `restart_app({ action: 'prepare_external_install' })`.
  ///   If shutdown is refused (active recording, in-flight export, unsaved edit,
  ///   unpersisted retry drafts), `update.install()` is NEVER called and the
  ///   already-downloaded update stays ready for retry. If `update.install()`
  ///   itself fails (e.g. UAC cancelled or `ShellExecuteW` error), invokes
  ///   `restart_app({ action: 'abort_external_install' })` to release the
  ///   closing lease and unfreeze the editor so the app is never wedged.
  ///
  /// Refusals and failures are caught here, translated into actionable
  /// clinician guidance via `formatRestartError`, recorded on `restartError`,
  /// and surfaced once via toast so both update surfaces (UpdateBanner,
  /// Settings → About) show inline + toast guidance without double-toasting.
  async relaunch(): Promise<void> {
    if (this.relaunching) return;
    this.relaunching = true;
    this.restartError = null;
    try {
      if (this.downloadedUpdate !== null) {
        try {
          await invoke('restart_app', { action: 'prepare_external_install' });
        } catch (prepareErr) {
          this.restartError = formatRestartError(prepareErr);
          console.error('Failed to prepare safe shutdown for update install:', prepareErr);
          toasts.error(this.restartError);
          return;
        }

        const pendingUpdate = this.downloadedUpdate;
        try {
          await pendingUpdate.install();
        } catch (installErr) {
          // Roll back the backend ClosingLease so the editor frontier,
          // producer admission, live diarization, and QUITTING gate recover cleanly.
          const abortErrMsg = await this.abortPreparedExternalInstall();

          const rawInstallErr = formatError(installErr);
          // Match Tauri 2's `Error::BadResourceId` ("The resource id {0} is invalid.")
          // as well as legacy/generic "invalid resource" messages (#138.5).
          if (
            rawInstallErr.includes('called before Update.download') ||
            /resource id\b.*\bis invalid|invalid resource/i.test(rawInstallErr)
          ) {
            // Preserve the known version before clearing `pendingRestart` so
            // an intervening `checkForUpdate()` that nulled `availableVersion`
            // never renders "FerriScribe null is available" (#138.6).
            const recoveredVersion = this.availableVersion ?? this.pendingRestart;
            await this.releaseDownloadedUpdate();
            this.pendingRestart = null;
            this.availableVersion = recoveredVersion;
            this.state = recoveredVersion !== null ? 'available' : 'idle';
            if (abortErrMsg !== null) {
              this.restartError = `The downloaded update expired and shutdown rollback failed (${abortErrMsg}). Please reload or restart FerriScribe.`;
              toasts.error(this.restartError);
            } else {
              this.restartError = null;
              toasts.error('The downloaded update package expired. Please download the update again.');
            }
            return;
          }

          const baseInstallError = formatRestartError(installErr, { stage: 'install' });
          this.restartError =
            abortErrMsg !== null
              ? `${baseInstallError} Shutdown rollback also failed (${abortErrMsg}) — please reload or restart FerriScribe if editing remains paused.`
              : baseInstallError;
          console.error('Failed to launch update installer:', installErr);
          toasts.error(this.restartError);
          return;
        }

        // On real Windows, `update.install()` exits the process after
        // launching the installer. If it resolves without terminating the
        // process, explicitly abort the prepared ClosingLease so the backend
        // never stays wedged with QUITTING=true and a frozen editor (#138.1).
        const postInstallAbortErr = await this.abortPreparedExternalInstall();
        this.downloadedUpdate = null;
        this.pendingWindowsInstall = false;
        this.pendingRestart = null;
        if (postInstallAbortErr !== null) {
          this.restartError = `The installer returned without restarting, and shutdown rollback failed (${postInstallAbortErr}). Please reload or restart FerriScribe.`;
          toasts.error(this.restartError);
        }
        return;
      }

      try {
        await invoke('restart_app');
        // Only a successful restart clears the pending-restart obligation.
        this.pendingRestart = null;
      } catch (e) {
        this.restartError = formatRestartError(e);
        console.error('Failed to relaunch:', e);
        toasts.error(this.restartError);
      }
    } finally {
      this.relaunching = false;
    }
  }

  /// Dismiss the banner (state → idle) without installing. The next auto-check
  /// or manual check will re-surface the banner if the version is still newer.
  /// A pending restart (or downloaded Windows installer) SURVIVES dismissal —
  /// `pendingRestart` is separate from banner visibility, so "Later" keeps the
  /// restart/install obligation reachable from Settings → About.
  dismiss(): void {
    if (this.state !== 'downloading' && !this.relaunching) {
      this.state = 'idle';
    }
  }

  /// Start the 12h auto-check interval. Only runs the check if
  /// `settings.state.auto_update_check` is true. Called on app launch and when
  /// the user toggles the setting on.
  startAutoCheck(): void {
    this.stopAutoCheck();
    if (!settings.state.auto_update_check) return;
    // Check immediately on start.
    void this.checkForUpdate();
    this.intervalId = setInterval(() => {
      if (settings.state.auto_update_check) {
        void this.checkForUpdate();
      }
    }, CHECK_INTERVAL_MS);
  }

  /// Stop the auto-check interval. Called when the user toggles the setting off.
  stopAutoCheck(): void {
    if (this.intervalId !== null) {
      clearInterval(this.intervalId);
      this.intervalId = null;
    }
  }
}

export const updater = new UpdaterStore();
