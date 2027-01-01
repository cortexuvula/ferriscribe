<script lang="ts">
  import { updater } from '../stores/updater.svelte';

  // `updater.relaunch()` translates typed backend restart refusals
  // (`RESTART_REFUSED_*`), populates `updater.restartError`, and toasts once.
  async function handleRestart() {
    await updater.relaunch();
  }
</script>

{#if updater.state === 'available' || updater.state === 'downloading' || updater.state === 'installed' || updater.state === 'error'}
  <div class="update-banner" role="alert">
    {#if updater.state === 'available'}
      <span class="banner-text">
        🟢 FerriScribe {updater.availableVersion} is available
      </span>
      <div class="banner-actions">
        <button class="btn-install" onclick={() => updater.downloadAndInstall()}>
          Download &amp; Install
        </button>
        <button class="btn-later" onclick={() => updater.dismiss()}>Later</button>
      </div>
    {:else if updater.state === 'downloading'}
      <span class="banner-text">Downloading… {updater.downloadProgress}%</span>
      <div class="progress-bar">
        <div class="progress-fill" style="width: {updater.downloadProgress}%"></div>
      </div>
    {:else if updater.state === 'installed'}
      <div class="installed-section">
        <span class="banner-text">
          {updater.pendingWindowsInstall ? '✓ Update ready to install' : '✓ Update installed'}
        </span>
        <div class="banner-actions">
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
          <button
            class="btn-later"
            disabled={updater.relaunching}
            onclick={() => updater.dismiss()}
          >
            Later
          </button>
        </div>
      </div>
      {#if updater.restartError}
        <span class="banner-text banner-error">⚠ {updater.restartError}</span>
      {/if}
    {:else if updater.state === 'error'}
      <span class="banner-text banner-error">⚠ Update failed: {updater.errorMessage}</span>
      <div class="banner-actions">
        <button class="btn-install" onclick={() => updater.downloadAndInstall()}>Retry</button>
        <button class="btn-later" onclick={() => updater.dismiss()}>Dismiss</button>
      </div>
    {/if}
  </div>
{/if}

<style>
  .update-banner {
    display: flex;
    align-items: center;
    justify-content: center;
    flex-wrap: wrap;
    gap: 14px;
    padding: 8px 16px;
    background-color: var(--bg-hover);
    border-bottom: 1px solid var(--border);
    font-size: 13px;
    color: var(--text-primary);
    flex-shrink: 0;
  }
  .banner-text { white-space: nowrap; }
  .banner-error { color: var(--danger-text); white-space: normal; }
  .banner-actions { display: flex; gap: 8px; }
  .btn-install {
    padding: 4px 14px; font-size: 12px; font-weight: 600; color: var(--text-inverse);
    background-color: var(--accent-solid); border: none;
    border-radius: var(--radius-sm); cursor: pointer;
  }
  .btn-install:hover:not(:disabled) { background-color: var(--accent-solid-hover); }
  .btn-install:disabled,
  .btn-later:disabled { opacity: 0.6; cursor: not-allowed; }
  .btn-install:focus-visible,
  .btn-later:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .btn-later {
    padding: 4px 10px; font-size: 12px; color: var(--text-secondary);
    background: none; border: none; cursor: pointer; text-decoration: underline;
  }
  .btn-later:hover:not(:disabled) { color: var(--text-primary); }
  .progress-bar {
    flex: 1; max-width: 200px; height: 6px; background-color: var(--border);
    border-radius: 3px; overflow: hidden;
  }
  .progress-fill {
    height: 100%; background-color: var(--accent);
    transition: width 0.3s ease;
  }
  .installed-section {
    display: flex; align-items: center; gap: 14px;
  }
</style>
