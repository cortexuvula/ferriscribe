<script lang="ts">
  import { onMount } from 'svelte';
  import { open as openDialog } from '@tauri-apps/plugin-dialog';
  import {
    backupConfigureFolder,
    classifyBackupHealth,
    describeWhen,
    getBackupStatus,
    installBackupSchedule,
    isFreshVerification,
    isProtected,
    onBackupJobEvent,
    parseTimeOfDay,
    refreshBackupToolCopy,
    runBackupNow,
    testBackupDestination,
    uninstallBackupSchedule,
    verificationAgeMs,
    type BackupJobEvent,
    type BackupJobResult,
    type BackupStatus,
    type CoverageSummary,
  } from '../../api/backup';
  import type { UnlistenFn } from '@tauri-apps/api/event';
  import { formatError } from '../../types/errors';
  import { describeBackupFailure } from '../../utils/backupErrors';
  import { backupStatusStore } from '../../stores/backupStatus.svelte';
  import { settings } from '../../stores/settings.svelte';
  import BackupWizard from './BackupWizard.svelte';
  import Callout from './Callout.svelte';
  import { confirmDialog } from '../../stores/confirm.svelte';

  let status = $state<BackupStatus | null>(null);
  let statusError = $state<string | null>(null);
  let busy = $state<string | null>(null); // which action is running
  let message = $state<{ kind: 'ok' | 'info' | 'error'; text: string } | null>(null);

  // Inline schedule time editor (macOS)
  let scheduleTimeValue = $state('02:00');
  let scheduleTimeDirty = $state(false);

  // Stage07 B2b2 (finding 2 + statusError authority): each refresh gets
  // a monotonic sequence number; a STALE out-of-order reply can never
  // overwrite a newer result, and a FAILED refresh drops the previously
  // loaded card (the old card is not evidence — an unknown state must
  // not stay green).
  let refreshSeq = 0;
  let refreshing = $state(false);

  // Drill log lines (Back up now)
  let jobLines = $state<BackupJobEvent[]>([]);
  let jobRunning = $state(false);
  let disposed = false;

  function pad2(n: number): string {
    return String(n).padStart(2, '0');
  }

  async function refresh() {
    if (disposed) return;
    const seq = ++refreshSeq;
    refreshing = true;
    try {
      const s = await getBackupStatus();
      if (disposed || seq !== refreshSeq) return; // a newer request superseded this reply
      status = s;
      statusError = null;
      // Keep the global StatusBar / BackupHealthBanner store in sync.
      backupStatusStore.status = s;
      backupStatusStore.error = null;
      if (!scheduleTimeDirty && s.scheduleHour != null && s.scheduleMinute != null) {
        scheduleTimeValue = `${pad2(s.scheduleHour)}:${pad2(s.scheduleMinute)}`;
      }
    } catch (e) {
      if (disposed || seq !== refreshSeq) return;
      // Authoritative unknown: the stale card goes away entirely.
      status = null;
      statusError = formatError(e) || 'failed to read backup status';
      backupStatusStore.status = null;
      backupStatusStore.error = statusError;
    } finally {
      if (!disposed && seq === refreshSeq) refreshing = false;
    }
  }

  onMount(() => {
    // Stage07 B2b2: unmount-before-listen-safe teardown, and a listener
    // failure must NOT prevent the initial status load/retry (the
    // refresh is unconditional, not chained after the subscription).
    let unlisten: UnlistenFn | null = null;
    void (async () => {
      try {
        const stop = await onBackupJobEvent((e) => {
          // Gate on `jobRunning` so events from the embedded BackupWizard's
          // runs never cross-talk into the pane's own job log.
          if (!disposed && jobRunning) jobLines.push(e);
        });
        if (disposed) {
          stop(); // unmounted while the listen promise was in flight
          return;
        }
        unlisten = stop;
      } catch {
        // Event subscription failing is non-fatal: the pane still
        // loads and can retry (progress lines are a bonus, not a gate).
      }
      if (disposed) return;
      await refresh();
    })();
    return () => {
      disposed = true;
      unlisten?.();
    };
  });

  async function handleUninstallSchedule() {
    if (jobRunning || busy !== null) return;
    busy = 'schedule';
    try {
      const ok = await confirmDialog({
        title: 'Remove backup schedule?',
        message:
          'Remove the daily backup schedule? Backups will stop running automatically. Existing backups are kept.',
        confirmLabel: 'Remove schedule',
        danger: true,
      });
      if (!ok || disposed) return;
      message = null;
      message = { kind: 'ok', text: await uninstallBackupSchedule() };
      if (!disposed) await refresh();
    } catch (e) {
      if (!disposed) {
        message = { kind: 'error', text: formatError(e) || 'schedule removal failed' };
      }
    } finally {
      if (!disposed) busy = null;
    }
  }

  async function handleChangeFolder() {
    if (jobRunning || busy !== null) return;
    busy = 'folder';
    message = null;
    try {
      const picked = await openDialog({
        directory: true,
        defaultPath: status?.destPath ?? undefined,
      });
      if (!picked || typeof picked !== 'string' || disposed) return;
      const probe = await testBackupDestination(picked);
      if (disposed) return;
      if (!probe.writable) {
        message = {
          kind: 'error',
          text: probe.problem || 'FerriScribe cannot write to that folder.',
        };
        return;
      }
      if (probe.isRemovableVolume === false) {
        const proceed = await confirmDialog({
          title: 'Use a folder on this computer?',
          message:
            'This folder appears to be on your computer’s internal drive. If this computer is lost or fails, a local folder won’t survive unless it syncs to cloud storage. Use it anyway?',
          confirmLabel: 'Use this folder',
        });
        if (!proceed || disposed) return;
      }
      const updated = await backupConfigureFolder(picked);
      if (disposed) return;
      settings.applyCommitted(updated);
      message = { kind: 'ok', text: 'Backup folder updated.' };
      await refresh();
    } catch (e) {
      if (!disposed) {
        message = { kind: 'error', text: formatError(e) || 'Could not update backup folder.' };
      }
    } finally {
      if (!disposed) busy = null;
    }
  }

  async function handleSaveScheduleTime() {
    if (jobRunning || busy !== null) return;
    const parsed = parseTimeOfDay(scheduleTimeValue);
    if (!parsed) {
      message = { kind: 'error', text: 'Pick a valid time of day (HH:MM).' };
      return;
    }
    busy = 'time';
    message = null;
    try {
      const [hour, minute] = parsed;
      await installBackupSchedule(hour, minute, null, null, null);
      if (disposed) return;
      scheduleTimeDirty = false;
      message = {
        kind: 'ok',
        text: `Daily backup time updated to ${pad2(hour)}:${pad2(minute)}.`,
      };
      await refresh();
    } catch (e) {
      if (!disposed) {
        message = { kind: 'error', text: formatError(e) || 'Could not update schedule time.' };
      }
    } finally {
      if (!disposed) busy = null;
    }
  }

  async function handleUpdateBackupTool() {
    if (jobRunning || busy !== null) return;
    busy = 'tool';
    message = null;
    try {
      const text = await refreshBackupToolCopy();
      if (disposed) return;
      message = { kind: 'ok', text };
      await refresh();
    } catch (e) {
      if (!disposed) {
        message = { kind: 'error', text: formatError(e) || 'Could not update the backup tool.' };
      }
    } finally {
      if (!disposed) busy = null;
    }
  }

  // Stage07 B2b2: run-now renders the STRUCTURED outcome — a queued
  // upload (`awaitingVerification`) is honest progress (informational,
  // never green "verified"); a status-write failure is never folded into
  // an ordinary success.
  function outcomeMessage(r: BackupJobResult): { kind: 'ok' | 'info' | 'error'; text: string } {
    if (r.statusWriteFailed) {
      return {
        kind: 'error',
        text: 'The backup ran, but saving its status FAILED — press Refresh to see the real state.',
      };
    }
    switch (r.outcome) {
      case 'verified':
        return { kind: 'ok', text: 'Backup verified — recovery check passed.' };
      case 'awaitingVerification':
        return {
          kind: 'info',
          text: 'Upload queued — waiting for independent verification on the backup server (not verified yet).',
        };
      case 'skipped':
        return {
          kind: 'error',
          text: 'Another backup was already running — this one was skipped.',
        };
      default:
        return {
          kind: 'error',
          text: 'Backup did not complete — check the guidance or Technical details below.',
        };
    }
  }

  async function handleRunNow() {
    if (!status?.wrappingKeyPresent || jobRunning || busy !== null) return;
    message = null;
    jobLines = [];
    jobRunning = true;
    try {
      const result = await runBackupNow();
      if (!disposed) message = outcomeMessage(result);
    } catch (e) {
      if (!disposed) {
        message = { kind: 'error', text: formatError(e) || 'Backup job could not start.' };
      }
    } finally {
      if (!disposed) {
        jobRunning = false;
        await refresh();
      }
    }
  }

  function fmtWhen(iso: string | null): string {
    return describeWhen(iso);
  }

  function humanOutcome(outcome: BackupJobResult['outcome']): string {
    switch (outcome) {
      case 'verified':
        return 'Verified';
      case 'awaitingVerification':
        return 'Uploaded — waiting for server confirmation';
      case 'skipped':
        return 'Skipped (another backup was already running)';
      default:
        return 'Failed';
    }
  }

  /** Plain-English note & audio summary that never displays "0 captured" as if
   *  0 notes were backed up when a clinician has text-only (audio-free) notes. */
  function describeCoveragePlain(c: CoverageSummary): { primary: string; gaps: string | null } {
    const notes = c.recordingCount;
    const noteWord = notes === 1 ? 'clinical note' : 'clinical notes';
    const audioParts: string[] = [];
    if (c.captured > 0) {
      audioParts.push(`${c.captured} audio ${c.captured === 1 ? 'recording' : 'recordings'}`);
    }
    if (c.audioFree > 0) {
      audioParts.push(`${c.audioFree} text-only ${c.audioFree === 1 ? 'note' : 'notes'}`);
    }
    const detail = audioParts.length > 0 ? ` (${audioParts.join(', ')})` : '';
    const scopeText = c.scope === 'LIBRARY' ? 'entire library' : 'this device';
    const primary = `${notes} ${noteWord}${detail} backed up · ${scopeText}`;

    const gapParts: string[] = [];
    if (c.missingRequired > 0) gapParts.push(`${c.missingRequired} missing audio`);
    if (c.unknown > 0) gapParts.push(`${c.unknown} unverified`);
    if (c.pending > 0) gapParts.push(`${c.pending} still saving`);
    if (c.excludedRemote > 0) gapParts.push(`${c.excludedRemote} stored on another device`);
    return {
      primary,
      gaps: gapParts.length > 0 ? gapParts.join(' · ') : null,
    };
  }

  const verified = $derived(status?.verifiedRecoveryPoint ?? null);
  const verifiedAge = $derived.by(() => {
    if (!verified) return null;
    return verificationAgeMs(verified.verifiedAt);
  });
  const verifiedFresh = $derived(verifiedAge !== null && isFreshVerification(verified!.verifiedAt));
  const verifiedTimeKnown = $derived(verifiedAge !== null && verifiedAge >= 0);

  const health = $derived.by(() => {
    if (!status) {
      return {
        code: 'never-ran' as const,
        severity: 'warn' as const,
        shortLabel: 'Unknown',
        summary: 'Backup status is unavailable.',
        needsAttention: false,
      };
    }
    return classifyBackupHealth(status);
  });

  const plainCoverage = $derived(verified ? describeCoveragePlain(verified.coverage) : null);

  const failureGuidance = $derived.by(() => {
    if (!status) return null;
    if (!status.failureCode && !status.lastAttemptFailure && !status.failure) return null;
    if (status.destinationKind === 'folder' && status.destinationMissing && status.destinationPresent) {
      // Drive was reconnected; the main banner already prompts Back up now cleanly.
      return null;
    }
    return describeBackupFailure(status.failureCode, status.destDisplayName);
  });

  // The ACTUAL limitation of the current setup — honest & non-misleading.
  const limitation = $derived.by(() => {
    if (!status) return null;
    if (!status.everRan && !verified) {
      return 'No backup has been run from this computer yet — run your first backup to create a verified recovery point.';
    }
    if (status.destinationKind === 'local-only') {
      return 'Backups currently exist only on this computer. Connect a USB drive or backup server to protect against hardware failure or theft.';
    }
    if (status.destinationKind === 'agent') {
      switch (status.remoteVerificationState) {
        case 'unconfigured':
          return 'Backup server is not fully configured — enter its URL, append token, and clinic trust export below.';
        case 'unavailable':
          return 'Backup server unreachable — your previous backup may still be there, but protection cannot be confirmed right now.';
        case 'noAnchor':
          if (status.remoteCandidateState === 'awaitingVerification') {
            return 'Upload queued — waiting for independent verification on the backup server. There is no verified current point yet.';
          }
          if (status.remoteCandidateState === 'unqualified') {
            return 'The last pending upload failed remote candidate validation — check your backup server settings and run a fresh backup.';
          }
          return 'No verified backup on the backup server yet — run a backup to create one.';
        case 'unqualified':
          return 'Backup server does not match the imported trust expectations — re-import the clinic trust export.';
        case 'current':
          return null;
        default:
          return null;
      }
    }
    if (!status.destinationPresent) {
      const drive = status.destDisplayName ? `“${status.destDisplayName}”` : 'your backup drive';
      return `Backup drive ${drive} is not connected — plug it in so backups can run again.`;
    }
    if (status.destinationMissing && status.destinationPresent) {
      return 'Your backup drive is connected again — click Back up now to update your backup.';
    }
    if (!verified) return 'No verified recovery point yet — run a backup to establish one.';
    if (!verifiedTimeKnown) return 'The last backup timestamp could not be read — run a backup to refresh it.';
    if (!verifiedFresh) return 'Your last verified backup is overdue (over 48 hours old) — run a backup to refresh it.';
    return null;
  });

  // Stage07 B2b2: TWO remote facts preserved inside Technical details.
  const remoteFacts = $derived.by(() => {
    if (!status || status.destinationKind !== 'agent') return [];
    const facts: { label: string; cls: string }[] = [];
    switch (status.remoteVerificationState) {
      case 'current':
        facts.push({ label: 'remote current anchor: verified current', cls: '' });
        break;
      case 'unavailable':
        facts.push({
          label: 'remote current anchor: unreachable (unknown right now)',
          cls: 'fail-line',
        });
        break;
      case 'unconfigured':
        facts.push({ label: 'remote current anchor: not configured', cls: 'fail-line' });
        break;
      case 'noAnchor':
        facts.push({
          label: 'remote current anchor: none yet (no verified point on the server)',
          cls: '',
        });
        break;
      case 'unqualified':
        facts.push({
          label: 'remote current anchor: does not match imported expectations',
          cls: 'fail-line',
        });
        break;
      default:
        facts.push({ label: 'remote current anchor: n/a', cls: '' });
    }
    switch (status.remoteCandidateState) {
      case 'awaitingVerification':
        facts.push({ label: 'pending upload: waiting for server confirmation', cls: '' });
        break;
      case 'current':
        facts.push({ label: 'pending upload: promoted to current', cls: '' });
        break;
      case 'superseded':
        facts.push({ label: 'pending upload: superseded by a newer point', cls: '' });
        break;
      case 'unqualified':
        facts.push({
          label: 'pending upload: rejected (unqualified candidate does not match target expectations)',
          cls: 'fail-line',
        });
        break;
      case null:
      case undefined:
        break;
      default:
        facts.push({
          label: `pending upload: unrecognized candidate state (${String(status.remoteCandidateState)})`,
          cls: 'fail-line',
        });
        break;
    }
    return facts;
  });

  const destinationLabel = $derived.by(() => {
    if (!status) return null;
    if (status.destinationKind === 'agent') {
      const target = status.targetUrl ? ` (${status.targetUrl})` : '';
      return status.sourceQualificationConfigured
        ? `Backup server${target} · verified trust settings`
        : `Backup server${target} · trust settings needed`;
    }
    if (status.destinationKind === 'folder') {
      const name = status.destDisplayName ? `“${status.destDisplayName}”` : 'Folder';
      return status.destinationPresent ? `${name} · connected` : `${name} · unplugged`;
    }
    return 'This computer only (no external backup drive selected)';
  });

  const scheduleSummary = $derived.by(() => {
    if (!status) return null;
    if (!status.scheduleSupported) return 'Manual backups (click Back up now anytime)';
    if (!status.scheduleInstalled) return 'Manual backups only (no daily schedule)';
    if (status.scheduleHour != null && status.scheduleMinute != null) {
      return `Daily at ${pad2(status.scheduleHour)}:${pad2(status.scheduleMinute)}`;
    }
    return 'Daily automatic backup enabled';
  });
</script>

<section class="settings-section">
  <h4 class="subsection-heading">Encrypted Backups</h4>
  <p class="subsection-hint">
    Keep an encrypted copy of your clinical notes, audio recordings, and settings on a USB drive,
    synced folder, or clinic backup server. Downloadable AI and Whisper models are excluded so
    backups stay fast and compact.
  </p>

  {#if statusError}
    <div class="callout-slot" data-testid="status-error">
      <Callout kind="warning">⚠ {statusError}</Callout>
    </div>
    <div class="callout-slot">
      <button
        class="btn-secondary"
        onclick={() => refresh()}
        disabled={refreshing}
        data-testid="retry-status"
      >
        {refreshing ? 'Retrying…' : 'Retry reading status'}
      </button>
    </div>
  {/if}

  {#if status && !isProtected(status) && limitation}
    <div class="callout-slot" data-testid="limitation-callout">
      <Callout kind="warning">⚠ {limitation}</Callout>
    </div>
  {/if}

  {#if status}
    <div
      class="status-card"
      class:bad={health.severity === 'bad'}
      class:warn={health.severity === 'warn'}
      class:info={health.severity === 'info'}
      class:good={health.severity === 'good'}
    >
      <div class="status-line" role="status">
        <span class="dot"></span>
        <strong data-testid="health-label">{health.shortLabel}</strong>
        <button
          class="btn-secondary refresh-btn"
          onclick={() => refresh()}
          disabled={refreshing}
          data-testid="refresh-status"
        >
          {refreshing ? 'Refreshing…' : 'Refresh'}
        </button>
      </div>

      <p class="status-summary" data-testid="health-summary">{health.summary}</p>

      {#if plainCoverage}
        <p class="coverage-summary" data-testid="coverage-summary">
          {plainCoverage.primary}
          {#if plainCoverage.gaps}
            <span class="coverage-gaps"> · {plainCoverage.gaps}</span>
          {/if}
        </p>
      {/if}

      <dl class="quick-facts">
        <div>
          <dt>Destination</dt>
          <dd data-testid="destination-summary">{destinationLabel}</dd>
        </div>
        <div>
          <dt>Recovery key</dt>
          <dd>{status.wrappingKeyPresent ? 'Set up' : 'Not set up yet'}</dd>
        </div>
        <div>
          <dt>Schedule</dt>
          <dd>{scheduleSummary}</dd>
        </div>
      </dl>

      {#if !status.toolCopyOk && status.scheduleInstalled}
        <div class="inline-alert" data-testid="tool-outdated-notice">
          <span>Your scheduled backup tool is outdated after an app update.</span>
          <button
            type="button"
            class="btn-secondary btn-compact"
            onclick={() => void handleUpdateBackupTool()}
            disabled={busy !== null || jobRunning}
            data-testid="update-backup-tool"
          >
            {busy === 'tool' ? 'Updating…' : 'Update backup tool'}
          </button>
        </div>
      {/if}

      {#if failureGuidance}
        <div class="failure-guidance" role="status" data-testid="failure-guidance">
          <strong>{failureGuidance.title}</strong>
          <p>{failureGuidance.guidance}</p>
        </div>
      {/if}

      <div class="primary-actions">
        <button
          class="btn-primary"
          onclick={handleRunNow}
          disabled={jobRunning || busy !== null || !status.wrappingKeyPresent}
        >
          {jobRunning ? 'Backing up…' : 'Back up now'}
        </button>

        {#if status.destinationKind !== 'agent'}
          <button
            type="button"
            class="btn-secondary"
            onclick={() => void handleChangeFolder()}
            disabled={jobRunning || busy !== null}
            data-testid="change-folder-btn"
          >
            {busy === 'folder'
              ? 'Updating…'
              : status.destinationKind === 'folder'
                ? 'Change folder'
                : 'Choose backup folder'}
          </button>
        {/if}

        {#if status.scheduleSupported && status.scheduleInstalled}
          <div class="inline-time-control">
            <label for="inline-schedule-time" class="inline-time-label">Daily time</label>
            <input
              id="inline-schedule-time"
              type="time"
              class="time-input"
              bind:value={scheduleTimeValue}
              oninput={() => (scheduleTimeDirty = true)}
              disabled={jobRunning || busy !== null}
              data-testid="inline-schedule-time"
            />
            <button
              type="button"
              class="btn-secondary btn-compact"
              onclick={() => void handleSaveScheduleTime()}
              disabled={jobRunning || busy !== null}
              data-testid="save-schedule-time"
            >
              {busy === 'time' ? 'Saving…' : 'Save time'}
            </button>
          </div>
        {/if}
      </div>

      {#if !status.wrappingKeyPresent}
        <p class="fail-line escrow-required-hint" data-testid="escrow-required-hint">
          Generate and print your recovery key in the setup wizard below before running a backup.
        </p>
      {/if}

      <details class="technical-details" data-testid="technical-details">
        <summary>Technical details</summary>
        <ul class="status-facts">
          {#if !status.everRan}
            <li data-testid="no-attempt">no local attempt recorded on this device</li>
          {/if}
          {#if status.everRan}
            <li>
              last attempt: {status.lastAttemptAt ? fmtWhen(status.lastAttemptAt) : 'unknown'}
            </li>
            {#if status.lastAttemptOutcome}
              <li data-testid="last-attempt-outcome">
                last attempt outcome: {humanOutcome(status.lastAttemptOutcome)}
              </li>
            {/if}
            {#if status.lastAttemptFailure}
              <li class="fail-line">last attempt error: {status.lastAttemptFailure}</li>
            {/if}
            <li>last snapshot: <code>{status.snapshotId ?? '—'}</code></li>
          {/if}
          {#if verified}
            <li data-testid="verified-point">
              verified point ({verified.scope === 'DEVICE' ? 'this device' : 'library'}):
              {verified.coverage.recordingCount} notes ·
              {verified.coverage.captured} captured /
              {verified.coverage.audioFree} text-only /
              {verified.coverage.excludedRemote} remote-excluded /
              {verified.coverage.pending} pending /
              {verified.coverage.missingRequired} missing /
              {verified.coverage.unknown} unknown
              {#if verified.coverage.missingRequired > 0 || verified.coverage.unknown > 0}
                <span class="fail-line">(coverage gaps — not complete)</span>
              {/if}
            </li>
            <li>
              verified for recovery: {verified.retentionQualified ? 'yes' : 'no'} · anchor gen
              {verified.anchorGeneration}
              {#if verified.commitSequence != null}
                · seq {verified.commitSequence}
              {/if}
            </li>
          {/if}
          {#if status.retentionReason && !status.retentionQualified}
            <li>verification note: {status.retentionReason}</li>
          {/if}
          {#if status.destinationKind === 'folder' && status.destPath}
            <li>configured folder: <code>{status.destPath}</code></li>
          {/if}
          {#each remoteFacts as f (f.label)}
            <li class={f.cls} data-testid="remote-fact">{f.label}</li>
          {/each}
        </ul>
      </details>
    </div>

    {#if jobLines.length > 0}
      <details class="job-log-details" open>
        <summary>Backup log ({jobLines.length})</summary>
        <div class="job-log" aria-live="polite">
          {#each jobLines as line, i (i)}
            <div class="job-line {line.kind}">
              {line.kind === 'ok' ? '✓' : line.kind === 'fail' ? '✗' : '·'} {line.line}
            </div>
          {/each}
        </div>
      </details>
    {/if}
  {/if}

  {#if message}
    <div class="message {message.kind}" role="status" data-testid="run-message">{message.text}</div>
  {/if}

  <div class="form-group-divider"></div>
  <BackupWizard onDone={() => refresh()} />
  {#if status?.scheduleInstalled}
    <div class="form-group">
      <button
        class="btn-secondary danger"
        onclick={handleUninstallSchedule}
        disabled={busy !== null || jobRunning}
      >
        Remove schedule
      </button>
    </div>
  {/if}
</section>

<style>
  .subsection-heading {
    font-size: 14px;
    font-weight: 600;
    margin: 0 0 6px;
    color: var(--text-primary);
  }
  .status-card {
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    padding: 14px 16px;
    margin-bottom: 12px;
    background: var(--bg-card);
  }
  .status-card.bad {
    border-color: var(--danger, #ef4444);
  }
  .status-card.warn {
    border-color: var(--warning, #d97706);
  }
  .status-card.info {
    border-color: var(--accent, #3b82f6);
  }
  .status-card.good {
    border-color: var(--success, #22c55e);
  }
  .status-line {
    display: flex;
    align-items: center;
    gap: 8px;
    margin-bottom: 6px;
    flex-wrap: wrap;
  }
  .dot {
    width: 10px;
    height: 10px;
    border-radius: 50%;
    background: var(--text-muted);
    flex-shrink: 0;
  }
  .bad .dot {
    background: var(--danger, #ef4444);
  }
  .warn .dot {
    background: var(--warning, #d97706);
  }
  .info .dot {
    background: var(--accent, #3b82f6);
  }
  .good .dot {
    background: var(--success, #22c55e);
  }
  .refresh-btn {
    padding: 3px 10px;
    font-size: 12px;
    margin-left: auto;
  }
  .status-summary {
    margin: 0 0 6px;
    font-size: 13px;
    color: var(--text-primary);
    line-height: 1.45;
  }
  .coverage-summary {
    margin: 0 0 10px;
    font-size: 12.5px;
    color: var(--text-secondary);
  }
  .coverage-gaps {
    color: var(--warning-text, #d97706);
    font-weight: 500;
  }
  .quick-facts {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(170px, 1fr));
    gap: 8px 14px;
    margin: 0 0 12px;
    padding: 10px 12px;
    background: var(--bg-secondary);
    border-radius: var(--radius-sm);
    font-size: 12px;
  }
  .quick-facts dt {
    color: var(--text-secondary);
    font-size: 11px;
    margin-bottom: 2px;
  }
  .quick-facts dd {
    margin: 0;
    color: var(--text-primary);
    font-weight: 500;
    overflow-wrap: anywhere;
  }
  .inline-alert {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    flex-wrap: wrap;
    padding: 8px 10px;
    margin-bottom: 10px;
    border-radius: var(--radius-sm);
    border: 1px solid color-mix(in srgb, var(--warning, #d97706) 45%, transparent);
    background: color-mix(in srgb, var(--warning, #d97706) 10%, transparent);
    font-size: 12px;
    color: var(--text-primary);
  }
  .failure-guidance {
    padding: 8px 10px;
    margin-bottom: 10px;
    border-radius: var(--radius-sm);
    border: 1px solid color-mix(in srgb, var(--danger, #dc2626) 40%, transparent);
    background: color-mix(in srgb, var(--danger, #dc2626) 8%, transparent);
    font-size: 12.5px;
  }
  .failure-guidance p {
    margin: 4px 0 0;
    color: var(--text-secondary);
  }
  .primary-actions {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }
  .inline-time-control {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    flex-wrap: wrap;
    margin-left: auto;
  }
  .inline-time-label {
    font-size: 12px;
    color: var(--text-secondary);
  }
  .time-input {
    padding: 4px 8px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--bg-primary);
    color: var(--text-primary);
    font-size: 12px;
  }
  .technical-details {
    margin-top: 12px;
    padding-top: 8px;
    border-top: 1px solid var(--border);
    font-size: 12px;
  }
  .technical-details summary,
  .job-log-details summary {
    cursor: pointer;
    color: var(--text-secondary);
    font-weight: 500;
    user-select: none;
  }
  .status-facts {
    margin: 8px 0 0;
    padding-left: 18px;
    font-size: 12px;
    color: var(--text-secondary);
  }
  .status-facts li {
    overflow-wrap: anywhere;
    margin-bottom: 3px;
  }
  .status-facts code {
    font-size: 11px;
    overflow-wrap: anywhere;
  }
  .fail-line {
    color: var(--danger-text);
  }
  .escrow-required-hint {
    font-size: 12px;
    margin: 8px 0 0;
  }
  .job-log-details {
    margin-bottom: 12px;
    font-size: 12px;
  }
  .job-log {
    font-family: ui-monospace, monospace;
    font-size: 11px;
    background: var(--bg-tertiary, #1f2937);
    border-radius: var(--radius-sm);
    padding: 8px 10px;
    max-height: 180px;
    overflow-y: auto;
    margin-top: 6px;
  }
  .job-line.ok {
    color: var(--success-text);
  }
  .job-line.fail {
    color: var(--danger-text);
  }
  .job-line.step {
    color: var(--text-primary);
  }
  .message {
    overflow-wrap: anywhere;
    font-size: 13px;
    margin: 8px 0;
  }
  .message.ok {
    color: var(--success-text);
  }
  .message.info {
    color: var(--warning-text, #d97706);
  }
  .message.error {
    color: var(--danger-text);
  }
  .form-group-divider {
    border-top: 1px solid var(--border);
    margin: 20px 0 16px;
  }
  .subsection-hint {
    font-size: 12px;
    color: var(--text-secondary);
    margin: 0 0 12px;
    line-height: 1.5;
  }
  .form-group {
    margin: 12px 0;
  }
  .btn-primary {
    padding: 8px 16px;
    background: var(--accent);
    color: var(--bg-primary);
    border: 1px solid var(--accent);
    border-radius: var(--radius-md);
    cursor: pointer;
    font-weight: 500;
  }
  .btn-primary:disabled {
    opacity: 0.5;
    cursor: default;
  }
  .btn-secondary {
    padding: 8px 16px;
    background: transparent;
    color: var(--text-primary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    cursor: pointer;
  }
  .btn-compact {
    padding: 5px 10px;
    font-size: 12px;
  }
  .btn-secondary:disabled {
    opacity: 0.5;
    cursor: default;
  }
  .btn-secondary.danger {
    border-color: color-mix(in srgb, var(--danger) 45%, transparent);
    color: var(--danger-text);
  }
  .btn-secondary.danger:hover:not(:disabled) {
    background: var(--danger-bg);
  }
  .callout-slot {
    margin-bottom: 10px;
  }
</style>
