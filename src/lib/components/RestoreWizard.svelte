<script lang="ts">
  import { onMount, onDestroy } from 'svelte';
  import { invoke } from '@tauri-apps/api/core';
  import { open as openDialog } from '@tauri-apps/plugin-dialog';
  import { formatError } from '../types/errors';
  import { formatBytesHuman } from '../utils/backupErrors';
  import {
    cancelRestoreSession,
    executeRestore,
    inspectFolderRestore,
    inspectServerRestore,
    onRecoveryExitBlocked,
    onRestoreProgress,
    type RestoreExecuteResult,
    type RestoreInspection,
    type RestoreProgressEvent,
  } from '../api/restore';

  interface Props {
    /** `standalone` = Maintenance Restore Mode shell; `recovery` = embedded in Recovery/Fatal dialog. */
    mode?: 'standalone' | 'recovery';
    /** Called when user returns to parent dialog in `recovery` mode. */
    onBackToDialog?: () => void;
  }
  const { mode = 'standalone', onBackToDialog }: Props = $props();

  type Step = 'source' | 'unlock' | 'preview' | 'done';
  type SourceKind = 'folder' | 'server';
  type UnlockMode = 'file' | 'typed';

  let step = $state<Step>('source');
  let sourceKind = $state<SourceKind | null>(null);

  // Step 1: Source
  let folderPath = $state('');
  let serverUrl = $state('');
  let serverToken = $state('');
  let trustOrCaText = $state('');
  let trustOrCaKind = $state<'none' | 'json' | 'pem'>('none');
  let trustFileInput: HTMLInputElement | undefined = $state();
  let sourceError = $state<string | null>(null);
  let sourceNotice = $state<string | null>(null);

  // Step 2: Unlock
  let unlockMode = $state<UnlockMode>('file');
  let keyFilePath = $state('');
  let keyHex = $state('');
  let checkCode = $state('');
  let inspecting = $state(false);
  let inspectError = $state<string | null>(null);

  // Step 3: Preview & Execute (opaque sessionId only — zero secrets stored in JS)
  let inspection = $state<RestoreInspection | null>(null);
  let selectedSnapshotId = $state('');
  let confirmReplaceExisting = $state(false);
  let forceConfirmRequired = $state(false);
  let restoring = $state(false);
  let progress = $state<RestoreProgressEvent | null>(null);
  let restoreError = $state<string | null>(null);
  let exitBlockedNotice = $state<string | null>(null);

  // Step 4: Complete
  let result = $state<RestoreExecuteResult | null>(null);
  let restarting = $state(false);
  let restartError = $state<string | null>(null);

  let disposed = false;
  let unlistenProgress: (() => void) | null = null;
  let unlistenExitBlocked: (() => void) | null = null;

  onMount(() => {
    void (async () => {
      try {
        const stopProg = await onRestoreProgress((ev) => {
          if (!disposed) progress = ev;
        });
        if (disposed) {
          stopProg();
        } else {
          unlistenProgress = stopProg;
        }
      } catch {
        // Non-fatal in test/non-event contexts.
      }
      try {
        const stopBlocked = await onRecoveryExitBlocked((msg) => {
          if (!disposed) exitBlockedNotice = msg;
        });
        if (disposed) {
          stopBlocked();
        } else {
          unlistenExitBlocked = stopBlocked;
        }
      } catch {
        // Non-fatal.
      }
    })();
  });

  function clearSecretsBestEffort() {
    // Best-effort UI hygiene: JS heap strings cannot be cryptographically
    // zeroized, so the Rust backend holds & zeroizes all credentials inside
    // `RestoreSessionStore`.
    keyHex = '';
    checkCode = '';
    serverToken = '';
  }

  function dropActiveSession() {
    const sid = inspection?.sessionId;
    if (sid) {
      void cancelRestoreSession(sid).catch(() => {});
    }
    inspection = null;
    selectedSnapshotId = '';
    confirmReplaceExisting = false;
    forceConfirmRequired = false;
  }

  onDestroy(() => {
    disposed = true;
    unlistenProgress?.();
    unlistenExitBlocked?.();
    clearSecretsBestEffort();
    dropActiveSession();
  });

  const needsReplacementConfirm = $derived.by(() => {
    if (forceConfirmRequired) return true;
    const state = inspection?.liveDataState;
    return (
      state === 'empty_with_residual_key' ||
      state === 'has_existing_data' ||
      state === 'locked_or_unreadable'
    );
  });

  const selectedSnapshot = $derived.by(
    () => inspection?.snapshots.find((s) => s.snapshotId === selectedSnapshotId) ?? null,
  );

  const canProceedSource = $derived.by(() => {
    if (sourceKind === 'folder') return folderPath.trim().length > 0;
    if (sourceKind === 'server') {
      const trimmedUrl = serverUrl.trim();
      return trimmedUrl.toLowerCase().startsWith('https://') && serverToken.trim().length > 0;
    }
    return false;
  });

  const canInspect = $derived.by(() => {
    if (inspecting) return false;
    if (unlockMode === 'file') return keyFilePath.trim().length > 0;
    return keyHex.trim().length > 0;
  });

  async function pickFolderSource() {
    sourceError = null;
    sourceNotice = null;
    restartError = null;
    try {
      const picked = await openDialog({ directory: true });
      if (typeof picked === 'string' && picked.trim()) {
        folderPath = picked;
        sourceKind = 'folder';
      }
    } catch (e) {
      sourceError = formatError(e) || 'Could not open folder picker.';
    }
  }

  function handleTrustOrCaFileChange(event: Event) {
    const input = event.currentTarget as HTMLInputElement;
    const file = input.files?.[0];
    if (!file) return;
    const reader = new FileReader();
    reader.onload = () => {
      if (typeof reader.result === 'string' && !disposed) {
        const text = reader.result.trim();
        trustOrCaText = text;
        trustOrCaKind = text.startsWith('{') ? 'json' : text.includes('BEGIN CERTIFICATE') ? 'pem' : 'none';
        sourceError = null;
      }
    };
    reader.onerror = () => {
      if (!disposed) sourceError = 'Could not read the selected trust or certificate file.';
    };
    reader.readAsText(file);
    input.value = '';
  }

  function continueFromSource() {
    sourceError = null;
    sourceNotice = null;
    restartError = null;
    inspectError = null;
    if (sourceKind === 'server') {
      const trimmedUrl = serverUrl.trim();
      if (trimmedUrl.toLowerCase().startsWith('http://')) {
        sourceError =
          'Backup Server restore requires HTTPS (https://). Plain HTTP is not permitted for clinical backups.';
        return;
      }
      if (!trimmedUrl.toLowerCase().startsWith('https://')) {
        sourceError = 'Enter a valid https:// Backup Server URL.';
        return;
      }
      if (!serverToken.trim()) {
        sourceError = 'Enter your Backup Server access token.';
        return;
      }
    }
    if (!canProceedSource) return;
    step = 'unlock';
  }

  async function pickKeyFile() {
    inspectError = null;
    try {
      const picked = await openDialog({
        multiple: false,
        filters: [{ name: 'FerriScribe Recovery Key', extensions: ['escrow', 'txt'] }],
      });
      if (typeof picked === 'string' && picked.trim()) {
        keyFilePath = picked;
      }
    } catch (e) {
      inspectError = formatError(e) || 'Could not open file picker.';
    }
  }

  async function handleInspect() {
    if (!canInspect) return;
    inspecting = true;
    inspectError = null;
    dropActiveSession();
    try {
      const keyFileArg = unlockMode === 'file' ? keyFilePath.trim() : null;
      const keyHexArg = unlockMode === 'typed' ? keyHex.trim() : null;
      const checkCodeArg = unlockMode === 'typed' && checkCode.trim() ? checkCode.trim() : null;

      let res: RestoreInspection;
      if (sourceKind === 'folder') {
        res = await inspectFolderRestore({
          sourcePath: folderPath.trim(),
          keyFilePath: keyFileArg,
          keyHex: keyHexArg,
          checkCode: checkCodeArg,
        });
      } else {
        const trimmedTrust = trustOrCaText.trim();
        const isJson = trimmedTrust.startsWith('{');
        const isPem = trimmedTrust.includes('BEGIN CERTIFICATE');
        res = await inspectServerRestore({
          url: serverUrl.trim(),
          token: serverToken.trim(),
          qualificationJson: isJson ? trimmedTrust : null,
          caPem: !isJson && isPem ? trimmedTrust : null,
          keyFilePath: keyFileArg,
          keyHex: keyHexArg,
          checkCode: checkCodeArg,
        });
      }
      if (disposed) {
        void cancelRestoreSession(res.sessionId).catch(() => {});
        return;
      }
      // Best-effort JS input clearing immediately after backend session holds credentials.
      clearSecretsBestEffort();
      inspection = res;
      selectedSnapshotId = res.snapshots[0]?.snapshotId ?? '';
      confirmReplaceExisting = false;
      forceConfirmRequired = false;
      restoreError = null;
      step = 'preview';
    } catch (e) {
      if (!disposed) {
        inspectError = formatError(e) || 'Could not unlock that backup.';
      }
    } finally {
      if (!disposed) inspecting = false;
    }
  }

  async function handleExecuteRestore() {
    if (!inspection || !selectedSnapshotId || restoring) return;
    if (needsReplacementConfirm && !confirmReplaceExisting) return;
    restoring = true;
    restoreError = null;
    exitBlockedNotice = null;
    progress = { phase: 'preparing', message: 'Starting restore…' };
    try {
      const res = await executeRestore({
        sessionId: inspection.sessionId,
        snapshotId: selectedSnapshotId,
        confirmReplaceExisting,
      });
      if (disposed) return;
      result = res;
      inspection = null;
      step = 'done';
    } catch (e) {
      if (!disposed) {
        const msg = formatError(e) || 'Restore failed.';
        if (msg.includes('CONFIRMATION_REQUIRED')) {
          forceConfirmRequired = true;
          restoreError =
            'Existing data or a saved encryption key was detected on this computer. Check the confirmation box below to replace it.';
        } else {
          restoreError = msg;
        }
      }
    } finally {
      if (!disposed) restoring = false;
    }
  }

  async function handleRestartNormal() {
    if (restoring || restarting) return;
    restarting = true;
    restartError = null;
    dropActiveSession();
    clearSecretsBestEffort();
    try {
      await invoke('restart_app_from_recovery');
    } catch (e) {
      if (!disposed) {
        restartError = formatError(e) || 'Could not restart FerriScribe automatically.';
        restarting = false;
        if (step === 'preview' && !inspection) {
          step = 'source';
        }
      }
    }
  }

  function handleBackFromPreview() {
    if (restoring) return;
    dropActiveSession();
    restoreError = null;
    inspectError = null;
    if (sourceKind === 'server' && !serverToken.trim()) {
      sourceNotice =
        'Your Backup Server access token was cleared for security after previewing. Re-enter your access token before inspecting again.';
      step = 'source';
    } else {
      step = 'unlock';
    }
  }

  function handleCancelWizard() {
    if (restoring || restarting) return;
    dropActiveSession();
    clearSecretsBestEffort();
    if (mode === 'recovery' && onBackToDialog) {
      onBackToDialog();
    } else {
      void handleRestartNormal();
    }
  }

  function formatDate(iso: string): string {
    const d = new Date(iso);
    if (Number.isNaN(d.getTime())) return iso;
    return d.toLocaleString();
  }
</script>

<div class="restore-shell" class:standalone={mode === 'standalone'} data-testid="restore-wizard">
  <div class="restore-card" role="dialog" aria-modal="true" aria-labelledby="restore-wizard-title">
    <div class="restore-header">
      <h2 id="restore-wizard-title">Restore from a FerriScribe backup</h2>
      <p class="subtitle">
        {#if step === 'source'}
          Step 1 of 3 · Choose where your backup is stored
        {:else if step === 'unlock'}
          Step 2 of 3 · Unlock with your recovery key
        {:else if step === 'preview'}
          Step 3 of 3 · Review and restore
        {:else}
          Restore complete
        {/if}
      </p>
    </div>

    {#if exitBlockedNotice}
      <div class="alert warn" role="alert" data-testid="exit-blocked-notice">
        {exitBlockedNotice}
      </div>
    {/if}

    {#if restartError}
      <p class="alert err" role="alert" data-testid="restore-restart-error">{restartError}</p>
    {/if}

    {#if step === 'source'}
      <div class="source-cards">
        <button
          type="button"
          class="source-card"
          class:selected={sourceKind === 'folder'}
          onclick={() => void pickFolderSource()}
          data-testid="restore-source-folder"
        >
          <strong>USB drive or backup folder</strong>
          <span>Pick your external backup drive, synced folder, or snapshot folder.</span>
          {#if sourceKind === 'folder' && folderPath}
            <code>{folderPath}</code>
          {/if}
        </button>

        <button
          type="button"
          class="source-card"
          class:selected={sourceKind === 'server'}
          onclick={() => {
            sourceKind = 'server';
            sourceError = null;
          }}
          data-testid="restore-source-server"
        >
          <strong>Backup Server (HTTPS)</strong>
          <span>Connect to your clinic's encrypted backup server.</span>
        </button>
      </div>

      {#if sourceKind === 'server'}
        <div class="form-stack">
          <label for="restore-url" class="field-label">Backup Server URL (HTTPS)</label>
          <input
            id="restore-url"
            type="text"
            bind:value={serverUrl}
            placeholder="https://backup.example.com"
          />

          <label for="restore-token" class="field-label">Access token</label>
          <input
            id="restore-token"
            type="password"
            bind:value={serverToken}
            oninput={() => (sourceNotice = null)}
            placeholder="Paste access token"
            autocomplete="off"
          />

          <div class="optional-header">
            <label for="restore-ca" class="field-label">
              Clinic IT trust export (.json) or custom CA certificate (.pem) — optional
            </label>
            <input
              bind:this={trustFileInput}
              type="file"
              accept=".json,.pem,.crt,application/json,application/x-pem-file"
              class="sr-file"
              onchange={handleTrustOrCaFileChange}
              data-testid="restore-ca-file-input"
            />
            <button
              type="button"
              class="link-btn"
              onclick={() => trustFileInput?.click()}
              data-testid="restore-load-ca-btn"
            >
              Load file
            </button>
          </div>
          <textarea
            id="restore-ca"
            rows="3"
            bind:value={trustOrCaText}
            oninput={() => {
              const t = trustOrCaText.trim();
              trustOrCaKind = t.startsWith('{')
                ? 'json'
                : t.includes('BEGIN CERTIFICATE')
                  ? 'pem'
                  : 'none';
            }}
            placeholder="Only needed if your clinic backup server uses a private CA certificate"
            spellcheck="false"
          ></textarea>
          {#if trustOrCaKind !== 'none'}
            <p class="hint">
              Detected {trustOrCaKind === 'json' ? 'Clinic IT trust export JSON' : 'custom CA PEM certificate'}.
            </p>
          {/if}
          <p class="hint">
            Recovery verifies backup encryption and database integrity directly using your recovery
            key (separate from remote retention qualification).
          </p>
        </div>
      {/if}

      {#if sourceNotice}
        <div class="info-box" role="status" data-testid="restore-source-notice">
          {sourceNotice}
        </div>
      {/if}

      {#if sourceError}
        <p class="alert err" role="alert" data-testid="restore-source-error">{sourceError}</p>
      {/if}

      <div class="actions">
        <button
          type="button"
          class="btn-secondary"
          onclick={handleCancelWizard}
          disabled={restarting}
          data-testid="restore-cancel-btn"
        >
          {mode === 'standalone' ? 'Cancel & return to FerriScribe' : 'Back'}
        </button>
        <button
          type="button"
          class="btn-primary"
          onclick={continueFromSource}
          disabled={!sourceKind || (sourceKind === 'folder' && !folderPath.trim())}
          data-testid="restore-source-continue"
        >
          Continue
        </button>
      </div>
    {:else if step === 'unlock'}
      <div class="tab-row" role="tablist">
        <button
          type="button"
          role="tab"
          aria-selected={unlockMode === 'file'}
          class="tab-btn"
          class:active={unlockMode === 'file'}
          onclick={() => {
            unlockMode = 'file';
            inspectError = null;
          }}
          data-testid="unlock-tab-file"
        >
          Select recovery file
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={unlockMode === 'typed'}
          class="tab-btn"
          class:active={unlockMode === 'typed'}
          onclick={() => {
            unlockMode = 'typed';
            inspectError = null;
          }}
          data-testid="unlock-tab-typed"
        >
          Type recovery key
        </button>
      </div>

      {#if unlockMode === 'file'}
        <div class="form-stack">
          <p class="hint">
            Choose either your saved <code>ferriscribe-backup-key.escrow</code> file or your saved
            <code>ferriscribe-backup-recovery-sheet.txt</code> file.
          </p>
          <button
            type="button"
            class="btn-secondary"
            onclick={() => void pickKeyFile()}
            disabled={inspecting}
            data-testid="pick-key-file-btn"
          >
            {keyFilePath ? 'Change recovery file…' : 'Choose recovery file…'}
          </button>
          {#if keyFilePath}
            <code>{keyFilePath}</code>
          {/if}
        </div>
      {:else}
        <div class="form-stack">
          <label for="restore-key-hex" class="field-label">
            64-character recovery key (spaces or line breaks are fine)
          </label>
          <textarea
            id="restore-key-hex"
            rows="4"
            bind:value={keyHex}
            placeholder="xxxx xxxx&#10;xxxx xxxx"
            spellcheck="false"
            autocomplete="off"
          ></textarea>
          <label for="restore-check-code" class="field-label">
            Verification tag (16-character check code from your sheet — optional)
          </label>
          <input
            id="restore-check-code"
            type="text"
            bind:value={checkCode}
            placeholder="Optional 16-char tag to catch typos early"
            autocomplete="off"
          />
        </div>
      {/if}

      {#if inspectError}
        <p class="alert err" role="alert" data-testid="restore-inspect-error">{inspectError}</p>
      {/if}

      <div class="actions">
        <button
          type="button"
          class="btn-secondary"
          onclick={() => {
            inspectError = null;
            step = 'source';
          }}
          disabled={inspecting}
          data-testid="unlock-back-btn"
        >
          Back
        </button>
        <button
          type="button"
          class="btn-primary"
          onclick={() => void handleInspect()}
          disabled={!canInspect}
          data-testid="restore-inspect-btn"
        >
          {inspecting ? 'Checking backup…' : 'Unlock & preview backup'}
        </button>
      </div>
    {:else if step === 'preview' && inspection}
      <div class="form-stack">
        {#if (inspection.skippedSnapshots?.length ?? 0) > 0}
          {@const skipped = inspection.skippedSnapshots ?? []}
          <div class="alert warn" role="alert" data-testid="restore-skipped-snapshots-warning">
            <p>
              <strong>{skipped.length} {skipped.length === 1 ? 'backup snapshot was' : 'backup snapshots were'} skipped:</strong>
              You can still restore any healthy backup listed below.
            </p>
            <ul class="skipped-list">
              {#each skipped as bad, idx (`${bad.snapshotId}-${idx}`)}
                <li>
                  {#if bad.createdAt}
                    <span>{formatDate(bad.createdAt)} · </span>
                  {/if}
                  <code>{bad.snapshotId}</code> — {bad.reason}
                </li>
              {/each}
            </ul>
          </div>
        {/if}

        {#if inspection.snapshots.length > 1}
          <label for="restore-snap-select" class="field-label">Choose backup point</label>
          <select
            id="restore-snap-select"
            bind:value={selectedSnapshotId}
            disabled={restoring}
            data-testid="restore-snapshot-select"
          >
            {#each inspection.snapshots as snap (snap.snapshotId)}
              <option value={snap.snapshotId}>
                {formatDate(snap.createdAt)} · {snap.recordingCount} notes · {formatBytesHuman(snap.totalBytes)}
              </option>
            {/each}
          </select>
        {/if}

        {#if selectedSnapshot}
          <div class="preview-box" data-testid="restore-preview-summary">
            <div><strong>Backup date:</strong> {formatDate(selectedSnapshot.createdAt)}</div>
            <div>
              <strong>Contents:</strong>
              {selectedSnapshot.recordingCount} clinical
              {selectedSnapshot.recordingCount === 1 ? 'note' : 'notes'}
              ({selectedSnapshot.audioFileCount} audio
              {selectedSnapshot.audioFileCount === 1 ? 'recording' : 'recordings'}{#if selectedSnapshot.audioFreeCount > 0},
                {selectedSnapshot.audioFreeCount} text-only{/if})
            </div>
            <div><strong>Backup size:</strong> {formatBytesHuman(selectedSnapshot.totalBytes)}</div>
          </div>
        {/if}

        {#if needsReplacementConfirm}
          <div class="alert warn" role="alert" data-testid="restore-replace-warning">
            <p>
              {#if inspection.liveDataState === 'empty_with_residual_key'}
                <strong>Existing encryption key found:</strong> A previous database key is still in
                this computer's keychain. Restoring will replace it with the key from your backup.
              {:else if inspection.liveDataState === 'has_existing_data'}
                <strong>Existing data on this computer:</strong>
                {#if inspection.existingRecordingCount != null}
                  This computer currently has {inspection.existingRecordingCount} saved clinical
                  {inspection.existingRecordingCount === 1 ? 'note' : 'notes'}.
                {:else}
                  This computer already has data in its FerriScribe folder.
                {/if}
                Restoring will park the current files and replace them with this backup.
              {:else if inspection.liveDataState === 'locked_or_unreadable'}
                <strong>Existing unreadable database on this computer:</strong> Restoring will park
                the current unreadable database and replace it with this verified backup.
              {:else}
                <strong>Existing data or encryption key detected:</strong> Existing data or a saved
                encryption key was detected on this computer. Restoring will park any existing
                files and replace them with this backup.
              {/if}
            </p>
            <label class="confirm-check">
              <input
                type="checkbox"
                bind:checked={confirmReplaceExisting}
                disabled={restoring}
                data-testid="restore-confirm-replace"
              />
              I understand — replace existing data on this computer with this backup
            </label>
          </div>
        {:else}
          <p class="ok" data-testid="restore-clean-ready">
            ✓ Ready to restore onto this computer. No existing clinical notes will be overwritten.
          </p>
        {/if}

        {#if restoring && progress}
          <div class="progress-box" role="status" data-testid="restore-progress">
            <strong>Working…</strong>
            {progress.message}
          </div>
        {/if}

        {#if restoreError}
          <p class="alert err" role="alert" data-testid="restore-execute-error">{restoreError}</p>
        {/if}
      </div>

      <div class="actions">
        <button
          type="button"
          class="btn-secondary"
          onclick={handleBackFromPreview}
          disabled={restoring}
          data-testid="restore-back-btn"
        >
          Back
        </button>
        <button
          type="button"
          class="btn-secondary"
          onclick={handleCancelWizard}
          disabled={restoring || restarting}
          data-testid="restore-cancel-btn"
        >
          {mode === 'standalone' ? 'Cancel & return to FerriScribe' : 'Cancel'}
        </button>
        <button
          type="button"
          class="btn-primary"
          onclick={() => void handleExecuteRestore()}
          disabled={restoring || !selectedSnapshotId || (needsReplacementConfirm && !confirmReplaceExisting)}
          data-testid="restore-execute-btn"
        >
          {restoring ? 'Restoring…' : 'Restore backup'}
        </button>
      </div>
    {:else if step === 'done' && result}
      <div class="ok-box" role="status" data-testid="restore-complete">
        <p><strong>✓ Your clinical notes and recordings have been restored.</strong></p>
        <p>
          Restored {result.filesRestored} verified file{result.filesRestored === 1 ? '' : 's'}
          ({result.recordingFiles} audio recording{result.recordingFiles === 1 ? '' : 's'}). Restart
          FerriScribe to open your restored library.
        </p>
      </div>

      {#if result.keystoreSkipped}
        <div class="info-box" role="status" data-testid="restore-keystore-skipped-notice">
          <strong>API keys were not transferred:</strong> Saved provider API keys from this older
          backup were tied to the previous computer and were not copied. Re-enter any provider API
          keys in Settings if needed.
        </div>
      {/if}

      {#if result.storagePathReset}
        <div class="info-box" role="status" data-testid="restore-storage-path-reset-notice">
          <strong>Recording storage reset to default:</strong> Your recordings were restored into
          FerriScribe's default storage folder. Update Recording Storage in Settings if you want to
          use a custom folder again.
        </div>
      {/if}

      <div class="actions">
        <button
          type="button"
          class="btn-primary"
          onclick={() => void handleRestartNormal()}
          disabled={restarting}
          data-testid="restore-restart-btn"
        >
          {restarting ? 'Restarting…' : 'Restart FerriScribe'}
        </button>
      </div>
    {/if}
  </div>
</div>

<style>
  .restore-shell {
    position: fixed;
    inset: 0;
    z-index: 9999;
    background: var(--scrim, rgba(0, 0, 0, 0.55));
    display: flex;
    align-items: flex-start;
    justify-content: center;
    padding: 24px;
    overflow: auto;
  }
  .restore-shell.standalone {
    background: var(--bg-primary);
  }
  .restore-card {
    background: var(--bg-card);
    color: var(--text-primary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    padding: 24px;
    max-width: 580px;
    width: 100%;
    margin: auto;
    box-shadow: var(--shadow-lg);
    display: flex;
    flex-direction: column;
    gap: 14px;
  }
  .restore-header h2 {
    margin: 0 0 4px;
    font-size: 18px;
  }
  .subtitle {
    margin: 0;
    font-size: 13px;
    color: var(--text-secondary);
  }
  .source-cards {
    display: grid;
    grid-template-columns: 1fr 1fr;
    gap: 10px;
  }
  .source-card {
    text-align: left;
    padding: 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--bg-secondary);
    display: flex;
    flex-direction: column;
    gap: 6px;
    font-size: 12.5px;
    cursor: pointer;
  }
  .source-card.selected {
    border-color: var(--accent);
    box-shadow: 0 0 0 1px var(--accent);
  }
  .source-card span {
    color: var(--text-secondary);
  }
  .form-stack {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .field-label {
    font-size: 12.5px;
    font-weight: 500;
  }
  .optional-header {
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: 8px;
  }
  .sr-file {
    display: none;
  }
  .link-btn {
    color: var(--accent);
    font-size: 12.5px;
    text-decoration: underline;
    cursor: pointer;
  }
  .tab-row {
    display: flex;
    gap: 8px;
  }
  .tab-btn {
    flex: 1;
    padding: 8px 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    font-size: 13px;
    background: var(--bg-secondary);
  }
  .tab-btn.active {
    border-color: var(--accent);
    background: color-mix(in srgb, var(--accent) 12%, var(--bg-card));
    font-weight: 500;
  }
  .preview-box {
    padding: 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--bg-secondary);
    display: flex;
    flex-direction: column;
    gap: 6px;
    font-size: 13px;
  }
  .progress-box,
  .ok-box {
    padding: 12px;
    border-radius: var(--radius-sm);
    border: 1px solid var(--border);
    background: var(--bg-secondary);
    font-size: 13px;
  }
  .ok-box {
    border-color: var(--success, #16a34a);
  }
  .ok {
    color: var(--success-text, #16a34a);
    font-size: 13px;
    margin: 0;
  }
  .hint {
    font-size: 12.5px;
    color: var(--text-secondary);
    margin: 0;
  }
  .alert {
    padding: 10px 12px;
    border-radius: var(--radius-sm);
    font-size: 12.5px;
    margin: 0;
  }
  .alert.err {
    border: 1px solid var(--danger, #dc2626);
    background: color-mix(in srgb, var(--danger, #dc2626) 12%, transparent);
    color: var(--danger-text, #ef4444);
  }
  .alert.warn {
    border: 1px solid var(--warning, #d97706);
    background: color-mix(in srgb, var(--warning, #d97706) 12%, transparent);
    color: var(--text-primary);
  }
  .skipped-list {
    margin: 6px 0 0;
    padding-left: 18px;
    display: flex;
    flex-direction: column;
    gap: 4px;
    font-size: 12px;
    max-height: 160px;
    overflow-y: auto;
  }
  .info-box {
    padding: 10px 12px;
    border-radius: var(--radius-sm);
    border: 1px solid var(--border);
    background: var(--bg-secondary);
    font-size: 12.5px;
    color: var(--text-primary);
  }
  .confirm-check {
    display: flex;
    align-items: flex-start;
    gap: 8px;
    margin-top: 8px;
    font-size: 12.5px;
    cursor: pointer;
  }
  .actions {
    display: flex;
    justify-content: flex-end;
    flex-wrap: wrap;
    gap: 8px;
    margin-top: 4px;
  }
  .btn-primary,
  .btn-secondary {
    padding: 8px 14px;
    border-radius: var(--radius-sm);
    font-size: 13px;
    border: 1px solid var(--border);
  }
  .btn-primary {
    background: var(--accent);
    border-color: var(--accent);
    color: var(--bg-primary);
    font-weight: 500;
  }
  .btn-secondary {
    background: transparent;
    color: var(--text-primary);
  }
  code {
    font-family: var(--font-mono, monospace);
    font-size: 12px;
    word-break: break-all;
  }
</style>
