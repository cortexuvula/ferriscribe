<script lang="ts">
  import { onMount } from 'svelte';
  import {
    getBackupStatus,
    isProtected,
    onBackupJobEvent,
    runBackupNow,
    uninstallBackupSchedule,
    describeWhen,
    isFreshVerification,
    verificationAgeMs,
    type BackupStatus,
    type BackupJobEvent,
    type BackupJobResult,
  } from '../../api/backup';
  import type { UnlistenFn } from '@tauri-apps/api/event';
  import { formatError } from '../../types/errors';
  import BackupWizard from './BackupWizard.svelte';
  import Callout from './Callout.svelte';
  import { confirmDialog } from '../../stores/confirm.svelte';

  let status = $state<BackupStatus | null>(null);
  let statusError = $state<string | null>(null);
  let busy = $state<string | null>(null); // which action is running
  let message = $state<{ kind: 'ok' | 'error'; text: string } | null>(null);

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

  async function refresh() {
    if (disposed) return;
    const seq = ++refreshSeq;
    refreshing = true;
    try {
      const s = await getBackupStatus();
      if (disposed || seq !== refreshSeq) return; // a newer request superseded this reply
      status = s;
      statusError = null;
    } catch (e) {
      if (disposed || seq !== refreshSeq) return;
      // Authoritative unknown: the stale card goes away entirely.
      status = null;
      statusError = formatError(e) || 'failed to read backup status';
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

  // Stage07 B2b2: run-now renders the STRUCTURED outcome — a queued
  // upload (`awaitingVerification`) is honest progress, not "verified";
  // a status-write failure is never folded into an ordinary success.
  function outcomeMessage(r: BackupJobResult): { kind: 'ok' | 'error'; text: string } {
    if (r.statusWriteFailed) {
      return {
        kind: 'error',
        text: 'The backup ran, but saving its status FAILED — press Refresh to see the real state.',
      };
    }
    switch (r.outcome) {
      case 'verified':
        return { kind: 'ok', text: 'Backup verified — an independent restore drill passed.' };
      case 'awaitingVerification':
        return {
          kind: 'ok',
          text: 'Upload queued — awaiting independent verification on the server (not verified yet).',
        };
      case 'skipped':
        return { kind: 'error', text: 'Another backup was already running — this one was skipped.' };
      default:
        return { kind: 'error', text: 'Backup job FAILED — see the log below.' };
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
        message = { kind: 'error', text: formatError(e) || 'backup job failed to start' };
      }
    } finally {
      if (!disposed) {
        jobRunning = false;
        await refresh();
      }
    }
  }

  // Stage07 B2b2 (finding 1+3): ONE shared wording helper — a future
  // timestamp reads "clock/time unknown" (never "just now"), an
  // invalid one "unknown time" (never "Invalid Date").
  function fmtWhen(iso: string | null): string {
    return describeWhen(iso);
  }

  // Stage04 B1b2: health is derived from the VERIFIED RECOVERY POINT,
  // never from a raw drillPassed boolean. The last ATTEMPT is displayed
  // separately and can fail while an older verified point is retained.
  // Stage07 B2b2: freshness uses the SHARED bounded predicate
  // (0 <= age < 48h) — future is not fresh.
  const verified = $derived(status?.verifiedRecoveryPoint ?? null);
  const verifiedAge = $derived.by(() => {
    if (!verified) return null;
    return verificationAgeMs(verified.verifiedAt); // null = invalid/absent
  });
  const verifiedFresh = $derived(verifiedAge !== null && isFreshVerification(verified!.verifiedAt));
  const verifiedTimeKnown = $derived(verifiedAge !== null && verifiedAge >= 0);

  const health = $derived.by(() => {
    if (!status) return { label: 'Unknown', cls: 'unknown' };
    // Stage09 P1: the verified point comes from the LIVE authenticated
    // anchor read (backup.rs), which the backend queries even when the
    // local last-attempt file is absent. A qualified verified point must
    // render on its own facts; only its ABSENCE plus no local attempt
    // stays an honest red "Never ran". No attempt timestamps are ever
    // fabricated for the no-attempt case.
    if (!status.everRan && !(verified && verified.retentionQualified === true)) {
      return { label: 'Never ran', cls: 'bad' };
    }
    // A drive that's simply unplugged is a WAITING state — the last
    // verified point is still on it and restorable; its time is NOT
    // refreshed by these failed runs.
    if (status.destinationMissing) {
      return {
        label: `Recovery drive unavailable — last verified ${fmtWhen(verified?.verifiedAt ?? status.lastRunAt)}`,
        cls: 'warn',
      };
    }
    if (status.everRan && (status.failure || !status.drillPassed)) {
      return verified
        ? { label: `Last attempt FAILED · verified point retained (${fmtWhen(verified.verifiedAt)})`, cls: 'warn' }
        : { label: 'Last backup attempt FAILED', cls: 'bad' };
    }
    if (!verified || verified.retentionQualified !== true) {
      return status.everRan
        ? { label: 'Last run not retention-qualified', cls: 'warn' }
        : { label: 'Never ran — no verified recovery point yet', cls: 'bad' };
    }
    if (verifiedAge === null) {
      // Finding 3: an invalid/absent verification time is honest
      // unknown wording, never "Invalid Date".
      return { label: 'Verified point stale (verification time unavailable)', cls: 'warn' };
    }
    if (verifiedAge < 0) {
      // Finding 1: a FUTURE verification time is a clock problem —
      // freshness unknown, never green, never "just now".
      return { label: `Verified point freshness unknown (verified ${fmtWhen(verified.verifiedAt)})`, cls: 'warn' };
    }
    if (!verifiedFresh) {
      return { label: `Verified point stale (verified ${fmtWhen(verified.verifiedAt)})`, cls: 'warn' };
    }
    if (status.destinationKind === 'agent') {
      // The remote anchor is the LIVE readback's current and fresh.
      return {
        label: `Verified on backup server · verified ${fmtWhen(verified.verifiedAt)}`,
        cls: 'good',
      };
    }
    if (status.destinationKind === 'folder') {
      return { label: `Verified recovery point in folder · verified ${fmtWhen(verified.verifiedAt)}`, cls: 'good' };
    }
    // DEVICE wording: this captured device only — never complete-library
    // or off-device claims for a local point.
    return {
      label: `Verified on this device — not off-device protection · ${fmtWhen(verified.verifiedAt)}`,
      cls: 'good',
    };
  });

  // The ACTUAL limitation of the current setup — never the old blanket
  // "protects this Mac only" line for every unprotected configuration.
  // Stage07 B2b2: agent limitations follow the LIVE remote state.
  const limitation = $derived.by(() => {
    if (!status) return null;
    // Stage09 P1: no local attempt file is its own honest fact — with a
    // live verified point the pane shows "no local attempt recorded"
    // separately, not a blanket limitation; without one it names the
    // missing first backup. Never fabricates attempt facts.
    if (!status.everRan && !verified) {
      return 'No backup has been run from this device yet — run your first backup to create a verified recovery point.';
    }
    if (status.destinationKind === 'local-only') {
      if (status.everRan || !verified) {
        return 'Backups currently protect this Mac only. Connect a backup drive or server to be safe against disk failure.';
      }
      return null; // a local verified point renders its own device-scope wording
    }
    if (status.destinationKind === 'agent') {
      switch (status.remoteVerificationState) {
        case 'unconfigured':
          return 'Remote target is not fully configured — enter its URL, append token and the admin trust export below.';
        case 'unavailable':
          return 'Backup server unreachable — the last verified point may exist there, but protection cannot be confirmed right now.';
        case 'noAnchor':
          // Stage09 P2: authenticated target, no verified point YET —
          // never worded as a trust mismatch or a re-import fix.
          if (status.remoteCandidateState === 'awaitingVerification') {
            return 'Upload queued — awaiting independent verification on the server. There is no verified current point yet.';
          }
          if (status.remoteCandidateState === 'unqualified') {
            return 'The last pending upload failed remote candidate validation — check the target configuration and run a fresh backup.';
          }
          return 'No verified recovery point on the backup server yet — run a backup to create one.';
        case 'unqualified':
          return 'Remote target does not match the imported trust expectations — re-import the admin trust export.';
        case 'current':
          return null; // protected (subject to the verified-point checks above)
        default:
          return null;
      }
    }
    if (status.destinationMissing) {
      return 'Recovery drive unavailable — reconnect it so backups can run again.';
    }
    if (!verified) return 'No verified recovery point yet — run a backup to establish one.';
    if (!verifiedTimeKnown) return 'The verified recovery point\u2019s time is unknown — run a backup to refresh it.';
    if (!verifiedFresh) return 'The verified recovery point is stale — run a backup to refresh it.';
    return null;
  });

  // Stage07 B2b2: TWO remote facts, rendered as two lines — the live
  // current anchor and the durable pending candidate. Never collapsed
  // into a single green success.
  const remoteFacts = $derived.by(() => {
    if (!status || status.destinationKind !== 'agent') return [];
    const facts: { label: string; cls: string }[] = [];
    switch (status.remoteVerificationState) {
      case 'current':
        facts.push({ label: 'remote current anchor: verified current', cls: '' });
        break;
      case 'unavailable':
        facts.push({ label: 'remote current anchor: unreachable (unknown right now)', cls: 'fail-line' });
        break;
      case 'unconfigured':
        facts.push({ label: 'remote current anchor: not configured', cls: 'fail-line' });
        break;
      case 'noAnchor':
        // Stage09 P2: neutral "not yet" — never a trust-mismatch line.
        facts.push({ label: 'remote current anchor: none yet (no verified point on the server)', cls: '' });
        break;
      case 'unqualified':
        facts.push({ label: 'remote current anchor: does not match imported expectations', cls: 'fail-line' });
        break;
      default:
        facts.push({ label: 'remote current anchor: n/a', cls: '' });
    }
    switch (status.remoteCandidateState) {
      case 'awaitingVerification':
        facts.push({ label: 'pending upload: awaiting independent verification', cls: '' });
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
      return status.sourceQualificationConfigured
        ? 'backup server · trust expectations imported'
        : 'backup server · trust expectations missing';
    }
    if (status.destinationKind === 'folder') {
      return status.destinationPresent ? 'folder · connected' : 'folder · NOT connected';
    }
    return 'this Mac only';
  });
</script>

<section class="settings-section">
  <h3 class="section-title">Backup</h3>
  <p class="subsection-hint">
    Encrypted backups to a drive, folder, or server of your choice. The daily schedule runs
    outside the app (launchd), so backups continue even if FerriScribe is closed. Recovery
    needs your printed recovery sheet (or the USB escrow file).
  </p>

  {#if statusError}
    <div class="callout-slot" data-testid="status-error">
      <Callout kind="warning">⚠ {statusError}</Callout>
    </div>
    <div class="callout-slot">
      <!-- Stage04 finding 2: a rejected status read is retriable ON THE
           SAME SCREEN — no navigation, no stranded pane. -->
      <button class="btn-secondary" onclick={() => refresh()} disabled={refreshing} data-testid="retry-status">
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
      class:bad={health.cls === 'bad'}
      class:warn={health.cls === 'warn'}
      class:good={health.cls === 'good'}
    >
      <div class="status-line" role="status">
        <span class="dot"></span>
        <strong data-testid="health-label">{health.label}</strong>
        <button
          class="btn-secondary refresh-btn"
          onclick={() => refresh()}
          disabled={refreshing}
          data-testid="refresh-status"
        >
          {refreshing ? 'Refreshing…' : 'Refresh'}
        </button>
      </div>
      <ul class="status-facts">
        {#if !status.everRan}
          <!-- Stage09 P1: the missing LOCAL attempt record is its own
               honest neutral fact — shown separately, never fabricated
               into timestamps, and never hiding the verified point. -->
          <li data-testid="no-attempt">no local attempt recorded on this device</li>
        {/if}
        {#if status.everRan}
          <li>last attempt: {status.lastAttemptAt ? fmtWhen(status.lastAttemptAt) : 'unknown'}</li>
          {#if status.lastAttemptOutcome}
            <li data-testid="last-attempt-outcome">last attempt outcome: {status.lastAttemptOutcome}</li>
          {/if}
          {#if status.lastAttemptFailure}
            <li class="fail-line">last attempt failed: {status.lastAttemptFailure}</li>
          {/if}
        {/if}
        {#if verified}
          <!-- Stage09 P1: the verified point + its coverage render
               INDEPENDENTLY of the local attempt record (the backend
               derives it from the live authenticated anchor read). -->
          <li data-testid="verified-point">
            verified point: {verified.scope === 'DEVICE' ? 'this device' : 'library'} ·
            {verified.coverage.captured} captured /
            {verified.coverage.excludedRemote} remote-excluded /
            {verified.coverage.pending} pending /
            {verified.coverage.missingRequired} missing /
            {verified.coverage.unknown} unknown
            {#if verified.coverage.missingRequired > 0 || verified.coverage.unknown > 0}
              <span class="fail-line">(coverage gaps — not complete)</span>
            {/if}
          </li>
        {/if}
        {#each remoteFacts as f (f.label)}
          <li class={f.cls} data-testid="remote-fact">{f.label}</li>
        {/each}
        {#if status.everRan}
          <li>last snapshot: <code>{status.snapshotId ?? '—'}</code></li>
          <li>pushed to: {status.pushedTo ?? 'local only (no destination configured)'}</li>
          {#if status.failure && !status.lastAttemptFailure}
            <li class="fail-line">failure: {status.failure}</li>
          {/if}
        {/if}
        <li>destination: {destinationLabel}</li>
        {#if status.destinationKind === 'local-only'}
          <li class="fail-line">a disk failure still loses everything — pick a destination below</li>
        {/if}
        <li>escrow key: {status.wrappingKeyPresent ? 'initialized' : 'not set up'}</li>
        <li>schedule: {status.scheduleInstalled ? 'installed' : 'not installed'}</li>
        {#if !status.toolCopyOk && status.scheduleInstalled}
          <li class="fail-line">backup tool outdated — reinstall the schedule to update it</li>
        {/if}
      </ul>
      <button
        class="btn-secondary"
        onclick={handleRunNow}
        disabled={jobRunning || busy !== null || !status.wrappingKeyPresent}
      >
        {jobRunning ? 'Running…' : 'Back up now'}
      </button>
      {#if !status.wrappingKeyPresent}
        <p class="fail-line escrow-required-hint" data-testid="escrow-required-hint">
          Generate and print your recovery key in the setup wizard below before running a backup.
        </p>
      {/if}
    </div>

    {#if jobLines.length > 0}
      <div class="job-log" aria-live="polite">
        {#each jobLines as line, i (i)}
          <div class="job-line {line.kind}">
            {line.kind === 'ok' ? '✓' : line.kind === 'fail' ? '✗' : '·'} {line.line}
          </div>
        {/each}
      </div>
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
  .status-card {
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    padding: 12px 14px;
    margin-bottom: 12px;
  }
  .status-card.bad { border-color: var(--danger, #ef4444); }
  .status-card.warn { border-color: var(--warning, #d97706); }
  .status-card.good { border-color: var(--success, #22c55e); }
  /* Stage09 P5: 320px @ 200% CSS zoom = 160 effective CSS px — the old
     single-line flex row pushed Refresh past the viewport (measured
     right edge 370px in a 320px viewport). Wrap the row instead of
     clipping the control; long snapshot IDs wrap rather than overflow. */
  .status-line { display: flex; align-items: center; gap: 8px; margin-bottom: 6px; flex-wrap: wrap; }
  .dot { width: 10px; height: 10px; border-radius: 50%; background: var(--text-muted); flex-shrink: 0; }
  .bad .dot { background: var(--danger, #ef4444); }
  .warn .dot { background: var(--warning, #d97706); }
  .good .dot { background: var(--success, #22c55e); }
  .refresh-btn { padding: 3px 10px; font-size: 12px; margin-left: auto; }
  .status-facts { margin: 0 0 10px 0; padding-left: 18px; font-size: 12px; color: var(--text-secondary); }
  .status-facts li { overflow-wrap: anywhere; }
  .status-facts code { font-size: 11px; overflow-wrap: anywhere; }
  .fail-line { color: var(--danger-text); }
  .escrow-required-hint { font-size: 12px; margin: 8px 0 0; }
  .job-log {
    font-family: ui-monospace, monospace;
    font-size: 11px;
    background: var(--bg-tertiary, #1f2937);
    border-radius: var(--radius-sm);
    padding: 8px 10px;
    max-height: 180px;
    overflow-y: auto;
    margin-bottom: 12px;
  }
  .job-line.ok { color: var(--success-text); }
  .job-line.fail { color: var(--danger-text); }
  /* Stage11 P6: the inherited --text-muted step text measured 2.801:1 light
     / 2.124:1 dark on the .job-log --bg-tertiary surface (sealed Stage09
     rendered gate) — below the 4.5:1 WCAG AA floor for this meaningful 11px
     live-region progress text. Scoped to THIS rule only: --text-primary
     measures 13.009:1 light / 7.628:1 dark on the same tertiary surface.
     Background, size, layout and distinct ok/fail cues unchanged. */
  .job-line.step { color: var(--text-primary); }
  .message { overflow-wrap: anywhere; }
  .message.ok { color: var(--success-text); font-size: 13px; margin: 8px 0; }
  .message.error { color: var(--danger-text); font-size: 13px; margin: 8px 0; }
  .form-group-divider { border-top: 1px solid var(--border); margin: 20px 0 16px; }
  /* Stage04 finding 4 (Stage07 scoped fix): the inherited --text-muted
     hint measured 3.32:1 light / 2.69:1 dark at 12px — below the 4.5:1
     WCAG AA floor. Scoped to THIS pane's hint only: --text-secondary
     measured 8.18:1 (light) / 5.53:1 (dark) in the Stage04 acceptance
     run. No global theme redesign. */
  .subsection-hint { font-size: 12px; color: var(--text-secondary); margin: 0 0 12px; line-height: 1.5; }
  .form-group { margin: 12px 0; }
  .btn-secondary {
    padding: 8px 16px;
    background: transparent;
    color: var(--text-primary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    cursor: pointer;
  }
  .btn-secondary:disabled { opacity: 0.5; cursor: default; }
  .btn-secondary.danger { border-color: color-mix(in srgb, var(--danger) 45%, transparent); color: var(--danger-text); }
  .btn-secondary.danger:hover:not(:disabled) { background: var(--danger-bg); }
  .callout-slot { margin-bottom: 10px; }
</style>
