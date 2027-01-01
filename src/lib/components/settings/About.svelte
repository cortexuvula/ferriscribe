<script lang="ts">
  import { settings } from '../../stores/settings.svelte';
  import { updater } from '../../stores/updater.svelte';
  import { save as saveDialog } from '@tauri-apps/plugin-dialog';
  import { exportSupportBundle } from '../../api/support';
  import { toasts } from '../../stores/toasts.svelte';
  import { formatError } from '../../types/errors';
  import TermsOfServiceModal from '../TermsOfServiceModal.svelte';

  const appVersion = __APP_VERSION__;

  let tosOpen = $state(false);
  const tosAcceptedAt = $derived(
    settings.state.tos_accepted_at
      ? new Date(settings.state.tos_accepted_at).toLocaleDateString()
      : null,
  );

  async function toggleAutoUpdate(e: Event) {
    const input = e.target as HTMLInputElement;
    const checked = input.checked;
    try {
      await settings.updateField('auto_update_check', checked);
    } catch {
      input.checked = settings.state.auto_update_check;
      return;
    }
    if (checked) {
      updater.startAutoCheck();
    } else {
      updater.stopAutoCheck();
    }
  }

  async function checkNow() {
    await updater.checkForUpdate();
  }

  // `updater.relaunch()` translates typed backend restart refusals
  // (`RESTART_REFUSED_*`), sets `updater.restartError`, and toasts once while
  // preserving `state` and `pendingRestart` so the restart can be retried.
  async function handleRestart() {
    await updater.relaunch();
  }

  let preparingLogs = $state(false);

  async function shareLogsForSupport() {
    preparingLogs = true;
    try {
      const selected = await saveDialog({
        title: 'Save support logs',
        defaultPath: 'ferriscribe-support-logs.txt',
        filters: [{ name: 'Text', extensions: ['txt'] }],
      });
      if (!selected) return;

      await exportSupportBundle(selected);
      toasts.success('Support logs saved. Send the file to your support contact.');
    } catch (e) {
      toasts.error(formatError(e));
    } finally {
      preparingLogs = false;
    }
  }
</script>

<div class="about-pane">
  <div class="version-section">
    <span class="app-icon" aria-hidden="true">🎙️</span>
    <div class="version-info">
      <h2>FerriScribe</h2>
      <span class="version-num">Version {appVersion}</span>
    </div>
  </div>

  <div class="form-group">
    <label class="checkbox-row">
      <input
        type="checkbox"
        checked={settings.state.auto_update_check}
        onchange={toggleAutoUpdate}
      />
      <span>
        <strong>Check for updates automatically</strong><br />
        <span class="form-hint">Checks GitHub Releases on launch and every 12 hours. No patient data is sent — only an anonymous version check.</span>
      </span>
    </label>
  </div>

  <div class="form-group">
    <button
      class="btn-check"
      onclick={checkNow}
      disabled={updater.state === 'checking' || updater.state === 'downloading' || updater.relaunching}
    >
      {updater.state === 'checking' ? 'Checking…' : 'Check for updates now'}
    </button>
    {#if updater.lastCheckedAt}
      <span class="last-checked">Last checked: {updater.lastCheckedAt.toLocaleString()}</span>
    {/if}
  </div>

  {#if updater.state === 'available'}
    <div class="update-status available">
      🟢 FerriScribe {updater.availableVersion} is available.
      <button class="btn-install" onclick={() => updater.downloadAndInstall()}>Download &amp; Install</button>
    </div>
  {:else if updater.state === 'downloading'}
    <div class="update-status downloading">
      Downloading… {updater.downloadProgress}%
      <div class="progress-bar"><div class="progress-fill" style="width: {updater.downloadProgress}%"></div></div>
    </div>
  {:else if updater.state === 'installed'}
    <div class="update-status installed">
      {updater.pendingWindowsInstall ? '✓ Update ready to install.' : '✓ Update installed.'}
      <button
        class="btn-install"
        disabled={updater.relaunching}
        onclick={() => handleRestart()}
      >
        {#if updater.relaunching}
          {updater.pendingWindowsInstall ? 'Installing…' : 'Restarting…'}
        {:else}
          {updater.pendingWindowsInstall ? 'Install & Restart' : 'Restart now'}
        {/if}
      </button>
      {#if updater.restartError}
        <span class="restart-error">⚠ {updater.restartError}</span>
      {/if}
    </div>
  {:else if updater.pendingRestart !== null}
    <!-- Banner dismissed ("Later") but a restart/install is still owed: the
         obligation must stay reachable here even though state === 'idle'. -->
    <div class="update-status installed">
      {#if updater.pendingWindowsInstall}
        ✓ FerriScribe {updater.pendingRestart} is ready — install &amp; restart to finish.
      {:else}
        ✓ FerriScribe {updater.pendingRestart} is installed — restart to finish.
      {/if}
      <button
        class="btn-install"
        disabled={updater.relaunching}
        onclick={() => handleRestart()}
      >
        {#if updater.relaunching}
          {updater.pendingWindowsInstall ? 'Installing…' : 'Restarting…'}
        {:else}
          {updater.pendingWindowsInstall ? 'Install & Restart' : 'Restart now'}
        {/if}
      </button>
      {#if updater.restartError}
        <span class="restart-error">⚠ {updater.restartError}</span>
      {/if}
    </div>
  {:else if updater.state === 'error'}
    <div class="update-status error">
      ⚠ {updater.errorMessage}
      <button class="btn-install" onclick={() => updater.downloadAndInstall()}>Retry</button>
    </div>
  {/if}

  <p class="privacy-note">
    FerriScribe never sends patient data to any server. Update checks contact
    only <code>github.com/cortexuvula/ferriscribe</code> for the
    latest version manifest.
  </p>

  <div class="form-group">
    <h3>Terms of Service</h3>
    <button class="btn-check" onclick={() => (tosOpen = true)}>View Terms of Service</button>
    <span class="form-hint">
      {#if tosAcceptedAt}
        Accepted {tosAcceptedAt}. Your use of FerriScribe remains governed by these Terms.
      {:else}
        Not yet accepted — you will be asked to accept on next launch.
      {/if}
    </span>
  </div>

  <div class="form-group">
    <h3>Diagnostic Code Catalogs</h3>
    <p class="privacy-note">
      All diagnostic code catalogs are bundled locally and queried offline — no external coding APIs are contacted.
    </p>
    <ul class="attribution-list">
      <li>
        <strong>ICD-9 (BC MSP):</strong> British Columbia Medical Services Plan (MSP) diagnostic code list.
      </li>
      <li>
        <strong>ICD-10 (ICD-10-CM):</strong> US CDC / CMS FY2026 ICD-10-CM diagnostic code set (Public Domain).
      </li>
      <li>
        <strong>ICD-11 (WHO MMS):</strong> World Health Organization International Classification of Diseases
        11th Revision (ICD-11) Mortality and Morbidity Statistics (MMS) 2025-01, licensed under
        <strong>CC BY-ND 3.0 IGO</strong> (<code>https://icd.who.int/</code>). Official WHO titles and official WHO URIs
        are preserved unmodified; parent-prefixed or cluster-composed display labels shown in the UI are
        application-derived display helpers distinct from official WHO titles.
      </li>
    </ul>
  </div>

  <div class="form-group">
    <h3>Support</h3>
    <button
      class="btn-check"
      onclick={shareLogsForSupport}
      disabled={preparingLogs}
    >
      {preparingLogs ? 'Preparing…' : 'Share logs for support'}
    </button>
    <span class="form-hint">Exports application logs with PHI (phone numbers, emails, etc.) automatically redacted. Safe to share with support.</span>
  </div>

  <TermsOfServiceModal open={tosOpen} onClose={() => (tosOpen = false)} />
</div>

<style>
  .about-pane { display: flex; flex-direction: column; gap: 20px; }
  .version-section { display: flex; align-items: center; gap: 16px; }
  .app-icon { font-size: 48px; }
  .version-info { display: flex; flex-direction: column; gap: 2px; }
  .version-info h2 { margin: 0; font-size: 22px; font-weight: 700; }
  .version-num { font-size: 13px; color: var(--text-secondary); }
  .form-group { display: flex; flex-direction: column; gap: 8px; }
  .checkbox-row { display: flex; gap: 10px; align-items: flex-start; cursor: pointer; font-size: 13px; }
  .checkbox-row input { margin-top: 3px; flex-shrink: 0; }
  .form-hint { font-size: 12px; color: var(--text-secondary); }
  .btn-check {
    align-self: flex-start; padding: 8px 16px; font-size: 13px; font-weight: 500;
    color: var(--text-primary); background-color: transparent;
    border: 1px solid var(--border); border-radius: var(--radius-sm); cursor: pointer;
  }
  .btn-check:hover:not(:disabled) { border-color: var(--accent); background-color: var(--bg-hover); }
  .btn-check:disabled { opacity: 0.6; cursor: not-allowed; }
  .last-checked { font-size: 12px; color: var(--text-secondary); }
  .update-status {
    padding: 12px; border-radius: var(--radius-md); font-size: 13px;
    display: flex; align-items: center; gap: 12px; flex-wrap: wrap;
  }
  .update-status.available { background-color: var(--success-bg); }
  .update-status.downloading { background-color: color-mix(in srgb, var(--accent) 10%, transparent); }
  .update-status.installed { background-color: var(--success-bg); }
  .update-status.error { background-color: var(--danger-bg); }
  .btn-install {
    padding: 4px 14px; font-size: 12px; font-weight: 600; color: var(--text-inverse);
    background-color: var(--accent-solid); border: none;
    border-radius: var(--radius-sm); cursor: pointer;
  }
  .btn-install:hover:not(:disabled) { background-color: var(--accent-solid-hover); }
  .btn-install:disabled { opacity: 0.6; cursor: not-allowed; }
  .progress-bar { flex: 1; min-width: 100px; height: 6px; background-color: var(--border); border-radius: 3px; overflow: hidden; }
  .progress-fill { height: 100%; background-color: var(--accent); transition: width 0.3s ease; }
  .restart-error { width: 100%; color: var(--danger-text); font-size: 12px; }
  .privacy-note { font-size: 11px; color: var(--text-secondary); line-height: 1.5; margin: 0; }
  .privacy-note code { font-family: var(--font-mono); }
  .attribution-list {
    margin: 0;
    padding-left: 18px;
    display: flex;
    flex-direction: column;
    gap: 6px;
    font-size: 11px;
    line-height: 1.5;
    color: var(--text-secondary);
  }
  .attribution-list code { font-family: var(--font-mono); }
</style>
