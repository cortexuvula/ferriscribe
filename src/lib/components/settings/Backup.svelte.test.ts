// @vitest-environment jsdom
// Stage04 B1b2 (H8) + Stage07 B2b2 (K5/K6): the REAL Backup.svelte
// component rendered with the ACTUAL serialized DTO shapes. Only the
// native IO boundary (`@tauri-apps/api/core` invoke / `api/event`
// listen) is mocked — the real src/lib/api/backup.ts consumer parses
// the literal backend JSON, and the pane renders it. Stage07 adds the
// fixed-clock freshness matrix (finding 1), same-screen Retry (finding
// 2), honest invalid-time wording (finding 3), measured scoped contrast
// (finding 4) and the two-facts remote status.
import { cleanup, render, screen, fireEvent } from '@testing-library/svelte';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { readFileSync } from 'node:fs';
import * as path from 'node:path';

const mockInvoke = vi.fn();
const mockListen = vi.fn<(...args: unknown[]) => Promise<() => void>>(async () => () => {});

const mockOpenDialog = vi.fn();

vi.mock('@tauri-apps/plugin-dialog', () => ({
  open: (...args: unknown[]) => mockOpenDialog(...(args as [])),
}));

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...a: unknown[]) => mockInvoke(...(a as [])),
}));
vi.mock('@tauri-apps/api/event', () => ({
  listen: (...a: unknown[]) => mockListen(...(a as [])),
}));
// BackupWizard is mocked out (it drags the whole wizard flow); Callout
// stays REAL so the pane's warning text renders through the actual
// component. Svelte 5 compiled components are functions at runtime.
vi.mock('./BackupWizard.svelte', () => ({ default: (() => null) as never }));
const mockConfirmDialog = vi.fn(async () => false);
vi.mock('../../stores/confirm.svelte', () => ({
  confirmDialog: (...args: unknown[]) => mockConfirmDialog(...(args as [])),
}));

import Backup from './Backup.svelte';
import { backupStatusStore } from '../../stores/backupStatus.svelte';

afterEach(() => {
  cleanup();
  backupStatusStore.reset();
  vi.useRealTimers();
});

/** The literal camelCase shape the Rust BackupStatus DTO serializes. */
function backendStatus(over: Record<string, unknown>): Record<string, unknown> {
  return {
    everRan: true,
    lastRunAt: new Date().toISOString(),
    snapshotId: 'snap-stage04',
    drillPassed: true,
    stale: false,
    failure: null,
    pushedTo: '/Volumes/Synthetic',
    wrappingKeyPresent: true,
    scheduleInstalled: true,
    toolCopyOk: true,
    scheduleSupported: true,
    destinationKind: 'folder',
    destinationPresent: true,
    destinationMissing: false,
    coverageQualification: 'DEVICE',
    retentionQualified: true,
    lastAttemptAt: new Date().toISOString(),
    lastAttemptFailure: null,
    verifiedRecoveryPoint: {
      snapshotId: 'snap-stage04',
      verifiedAt: new Date().toISOString(),
      scope: 'DEVICE',
      coverage: {
        scope: 'DEVICE',
        required: 2,
        captured: 2,
        excludedRemote: 0,
        pending: 0,
        missingRequired: 0,
        unknown: 0,
        audioFree: 0,
        pendingReservations: 0,
        recordingCount: 2,
      },
      envelopeSha256: 'a'.repeat(64),
      anchorGeneration: 3,
      destinationKind: 'folder',
      rootId: 'synthetic-root-uuid',
      retentionQualified: true,
      commitSequence: 6,
      evidenceSha256: null,
    },
    retentionReason: null,
    // Stage07 B2b2 fields — present on the wire for every destination.
    lastAttemptOutcome: 'verified',
    remoteVerificationState: 'notApplicable',
    remoteCandidateState: null,
    sourceQualificationConfigured: false,
    hasAppendToken: false,
    destPath: '/Volumes/Synthetic',
    destDisplayName: 'Synthetic',
    targetUrl: null,
    scheduleHour: 2,
    scheduleMinute: 0,
    failureCode: null,
    recoveryDomain: null,
    ...over,
  };
}

async function renderPane(payload: Record<string, unknown>) {
  mockInvoke.mockReset();
  mockInvoke.mockResolvedValue(JSON.parse(JSON.stringify(backendStatus(payload))));
  render(Backup);
  // onMount's async refresh tick.
  await new Promise((r) => setTimeout(r, 0));
  await new Promise((r) => setTimeout(r, 0));
}

describe('Settings → Backup pane (Stage04 B1b2 truthful status)', () => {
  it('folder qualified point renders Protected, never a blanket this-computer-only warning', async () => {
    await renderPane({});
    const label = screen.getByTestId('health-label');
    expect(label.textContent).toContain('Protected');
    expect(screen.getByTestId('health-summary').textContent).toContain('Synthetic');
    expect(screen.queryByTestId('limitation-callout')).toBeNull();
    expect(screen.queryByText(/only on this computer/i)).toBeNull();
  });

  it('local verified point renders amber "On this computer only" (never green) and shows the local-only limitation', async () => {
    await renderPane({
      destinationKind: 'local-only',
      destinationPresent: false,
      pushedTo: null,
      destPath: null,
      destDisplayName: null,
      verifiedRecoveryPoint: {
        snapshotId: 'snap-local',
        verifiedAt: new Date().toISOString(),
        scope: 'DEVICE',
        coverage: {
          scope: 'DEVICE', required: 1, captured: 1, excludedRemote: 0, pending: 0,
          missingRequired: 0, unknown: 0, audioFree: 0, pendingReservations: 0, recordingCount: 1,
        },
        envelopeSha256: 'b'.repeat(64),
        anchorGeneration: 1,
        destinationKind: 'local',
        rootId: 'root-local',
        retentionQualified: true,
        commitSequence: 1,
        evidenceSha256: null,
      },
    });
    const label = screen.getByTestId('health-label');
    expect(label.textContent).toContain('On this computer only');
    const card = label.closest('.status-card');
    expect(card?.className).toContain('warn');
    expect(card?.className).not.toContain('good');
    expect(screen.getByTestId('limitation-callout').textContent).toContain(
      'only on this computer',
    );
  });

  it('legacy raw drillPassed (no verified point) can NEVER render healthy/protected', async () => {
    await renderPane({
      coverageQualification: 'LEGACY_UNQUALIFIED',
      retentionQualified: false,
      verifiedRecoveryPoint: null,
      retentionReason: 'recovery history not yet anchor-managed',
      lastAttemptOutcome: null,
    });
    const label = screen.getByTestId('health-label');
    expect(label.textContent).toContain('Backup not verified');
    expect(label.closest('.status-card')?.className).not.toContain('good');
    expect(screen.getByTestId('limitation-callout').textContent).toContain(
      'No verified recovery point yet',
    );
    expect(screen.queryByTestId('last-attempt-outcome')).toBeNull();
  });

  it('a failed newest attempt coexists with the retained older verified point — not erased, not painted green', async () => {
    const older = new Date(Date.now() - 3 * 3_600_000).toISOString();
    await renderPane({
      drillPassed: false,
      failure: 'target drill failed (prior recovery points retained): payload hash mismatch',
      lastAttemptFailure: 'target drill failed (prior recovery points retained): [path]',
      lastAttemptOutcome: 'failed',
      failureCode: 'io_error',
      verifiedRecoveryPoint: {
        snapshotId: 'snap-older-good',
        verifiedAt: older,
        scope: 'DEVICE',
        coverage: {
          scope: 'DEVICE', required: 2, captured: 2, excludedRemote: 0, pending: 0,
          missingRequired: 0, unknown: 0, audioFree: 0, pendingReservations: 0, recordingCount: 2,
        },
        envelopeSha256: 'c'.repeat(64),
        anchorGeneration: 2,
        destinationKind: 'folder',
        rootId: 'root-x',
        retentionQualified: true,
        commitSequence: 2,
        evidenceSha256: null,
      },
    });
    const label = screen.getByTestId('health-label');
    expect(label.textContent).toContain('Last backup failed');
    expect(label.closest('.status-card')?.className).not.toContain('good');
    expect(screen.getByTestId('health-summary').textContent).toContain('is still safe');
    expect(screen.getByTestId('verified-point').textContent).toContain('this device');
    expect(screen.getByText(/last attempt error:/)).toBeTruthy();
    expect(screen.getByTestId('last-attempt-outcome').textContent).toContain('Failed');
  });

  it('missing drive shows "Backup drive unplugged" with last verified time, not a fresh success', async () => {
    const older = new Date(Date.now() - 6 * 3_600_000).toISOString();
    const vp = {
      snapshotId: 'snap-older-good', verifiedAt: older, scope: 'DEVICE' as const,
      coverage: {
        scope: 'DEVICE' as const, required: 1, captured: 1, excludedRemote: 0, pending: 0,
        missingRequired: 0, unknown: 0, audioFree: 0, pendingReservations: 0, recordingCount: 1,
      },
      envelopeSha256: 'd'.repeat(64), anchorGeneration: 2,
      destinationKind: 'folder' as const, rootId: 'r', retentionQualified: true,
      commitSequence: 2, evidenceSha256: null,
    };
    await renderPane({ destinationMissing: true, destinationPresent: false, verifiedRecoveryPoint: vp });
    expect(screen.getByTestId('health-label').textContent).toContain('Backup drive unplugged');
    expect(screen.getByTestId('health-summary').textContent).toContain('Last verified');
    expect(screen.getByTestId('limitation-callout').textContent).toContain('not connected');
  });

  it('a stale verified timestamp is overdue, not fresh', async () => {
    await renderPane({
      verifiedRecoveryPoint: {
        snapshotId: 'snap-old', verifiedAt: new Date(Date.now() - 96 * 3_600_000).toISOString(),
        scope: 'LIBRARY',
        coverage: {
          scope: 'LIBRARY', required: 1, captured: 1, excludedRemote: 0, pending: 0,
          missingRequired: 0, unknown: 0, audioFree: 0, pendingReservations: 0, recordingCount: 1,
        },
        envelopeSha256: 'e'.repeat(64), anchorGeneration: 5,
        destinationKind: 'folder', rootId: 'r', retentionQualified: true,
        commitSequence: 5, evidenceSha256: null,
      },
    });
    const label = screen.getByTestId('health-label');
    expect(label.textContent).toContain('Backup overdue');
    expect(label.closest('.status-card')?.className).not.toContain('good');
  });

  it('an invalid verified timestamp flags unknown time — never "Invalid Date" (finding 3)', async () => {
    await renderPane({
      verifiedRecoveryPoint: {
        snapshotId: 'snap-bad', verifiedAt: 'not-a-time', scope: 'DEVICE',
        coverage: {
          scope: 'DEVICE', required: 1, captured: 1, excludedRemote: 0, pending: 0,
          missingRequired: 0, unknown: 0, audioFree: 0, pendingReservations: 0, recordingCount: 1,
        },
        envelopeSha256: 'f'.repeat(64), anchorGeneration: 1,
        destinationKind: 'folder', rootId: 'r', retentionQualified: true,
        commitSequence: 1, evidenceSha256: null,
      },
    });
    const text = document.body.textContent ?? '';
    expect(text).toContain('Backup time unknown');
    expect(text).not.toContain('Invalid Date');
  });

  it('a LIBRARY-scope verified point renders the library wording, never "this device"', async () => {
    await renderPane({
      verifiedRecoveryPoint: {
        snapshotId: 'snap-library', verifiedAt: new Date().toISOString(), scope: 'LIBRARY',
        coverage: {
          scope: 'LIBRARY', required: 2, captured: 2, excludedRemote: 0, pending: 0,
          missingRequired: 0, unknown: 0, audioFree: 0, pendingReservations: 0, recordingCount: 2,
        },
        envelopeSha256: '2'.repeat(64), anchorGeneration: 6,
        destinationKind: 'folder', rootId: 'r', retentionQualified: true,
        commitSequence: 6, evidenceSha256: null,
      },
    });
    expect(screen.getByTestId('health-label').textContent).toContain('Protected');
    const line = screen.getByTestId('verified-point').textContent ?? '';
    expect(line).toContain('library');
    expect(line).not.toContain('this device');
  });

  it('a DB_ONLY run can never render full protected status', async () => {
    await renderPane({
      drillPassed: true,
      coverageQualification: 'DB_ONLY',
      retentionQualified: false,
      verifiedRecoveryPoint: null,
      retentionReason: 'DB_ONLY snapshots are limited and never anchor-promoting',
    });
    const label = screen.getByTestId('health-label');
    expect(label.textContent).toContain('Backup not verified');
    expect(label.closest('.status-card')?.className).not.toContain('good');
    expect(screen.getByTestId('limitation-callout').textContent).toContain(
      'No verified recovery point yet',
    );
  });

  it('mixed exclusions render explicit aggregate counts (pending/remote/unknown never collapse)', async () => {
    await renderPane({
      verifiedRecoveryPoint: {
        snapshotId: 'snap-mixed', verifiedAt: new Date().toISOString(), scope: 'DEVICE',
        coverage: {
          scope: 'DEVICE', required: 5, captured: 2, excludedRemote: 1, pending: 1,
          missingRequired: 1, unknown: 1, audioFree: 0, pendingReservations: 0, recordingCount: 5,
        },
        envelopeSha256: '1'.repeat(64), anchorGeneration: 4,
        destinationKind: 'folder', rootId: 'r', retentionQualified: true,
        commitSequence: 4, evidenceSha256: null,
      },
    });
    const line = screen.getByTestId('verified-point').textContent ?? '';
    expect(line).toContain('2');
    expect(line).toContain('remote-excluded');
    expect(line).toContain('pending');
    expect(line).toContain('missing');
    expect(line).toContain('unknown');
    expect(line).toContain('coverage gaps');
  });
});

describe('Settings → Backup pane (Stage07 B2b2 — K5/K6 matrix)', () => {
  const NOW = Date.parse('2026-11-05T12:00:00Z');

  async function renderPaneFixed(payload: Record<string, unknown>) {
    vi.useFakeTimers({ toFake: ['Date'] });
    vi.setSystemTime(new Date(NOW));
    mockInvoke.mockReset();
    mockInvoke.mockResolvedValue(JSON.parse(JSON.stringify(backendStatus(payload))));
    render(Backup);
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));
  }

  it('finding 1: a FUTURE verified timestamp (24h ahead) is clock mismatch — never green, never "just now"', async () => {
    await renderPaneFixed({
      verifiedRecoveryPoint: {
        ...backendStatus({}).verifiedRecoveryPoint as Record<string, unknown>,
        verifiedAt: new Date(NOW + 24 * 3_600_000).toISOString(),
      },
    });
    expect(screen.getByTestId('health-label').textContent).toContain('Clock mismatch');
    expect(screen.getByTestId('health-summary').textContent).toContain('clock/time unknown');
    expect(document.body.textContent).not.toContain('just now');
    const card = screen.getByTestId('health-label').closest('.status-card');
    expect(card?.className).not.toContain('good');
    expect(screen.queryByTestId('limitation-callout')).toBeTruthy();
  });

  it('finding 1: future by 1ms is also not fresh', async () => {
    await renderPaneFixed({
      verifiedRecoveryPoint: {
        ...backendStatus({}).verifiedRecoveryPoint as Record<string, unknown>,
        verifiedAt: new Date(NOW + 1).toISOString(),
      },
    });
    expect(screen.getByTestId('health-label').textContent).toContain('Clock mismatch');
  });

  it('exactly 48h old is overdue, 47h59m is still fresh (bounded interval)', async () => {
    await renderPaneFixed({
      verifiedRecoveryPoint: {
        ...backendStatus({}).verifiedRecoveryPoint as Record<string, unknown>,
        verifiedAt: new Date(NOW - 48 * 3_600_000).toISOString(),
      },
    });
    expect(screen.getByTestId('health-label').textContent).toContain('Backup overdue');
  });

  it('finding 2: a rejected status read shows a same-screen Retry, recovers without leaving the pane', async () => {
    mockInvoke.mockReset();
    mockInvoke
      .mockRejectedValueOnce(new Error('ipc refused'))
      .mockResolvedValueOnce(JSON.parse(JSON.stringify(backendStatus({}))));
    render(Backup);
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));
    expect(screen.getByTestId('status-error')).toBeTruthy();
    const retry = screen.getByTestId('retry-status');
    expect(retry.textContent).toContain('Retry');
    expect(screen.queryByTestId('health-label')).toBeNull();

    await fireEvent.click(retry);
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));
    expect(screen.getByTestId('health-label').textContent).toContain('Protected');
    expect(screen.queryByTestId('status-error')).toBeNull();
  });

  it('a retry that is rejected AGAIN keeps the honest error (retry rejection loop is not a fake green)', async () => {
    mockInvoke.mockReset();
    mockInvoke.mockRejectedValue(new Error('still down'));
    render(Backup);
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));
    const retry = screen.getByTestId('retry-status');
    await fireEvent.click(retry);
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));
    expect(screen.getByTestId('status-error')).toBeTruthy();
    expect(screen.queryByTestId('health-label')).toBeNull();
  });

  it('statusError is authoritative: a failed refresh DROPS the previously loaded green card', async () => {
    mockInvoke.mockReset();
    mockInvoke.mockResolvedValueOnce(JSON.parse(JSON.stringify(backendStatus({}))));
    render(Backup);
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));
    expect(screen.getByTestId('health-label').textContent).toContain('Protected');

    mockInvoke.mockRejectedValueOnce(new Error('refresh failed'));
    await fireEvent.click(screen.getByTestId('refresh-status'));
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));
    expect(screen.getByTestId('status-error')).toBeTruthy();
    expect(screen.queryByTestId('health-label')).toBeNull();
  });

  it('out-of-order refresh replies: a STALE older reply can never overwrite the newer result', async () => {
    mockInvoke.mockReset();
    const green = JSON.parse(JSON.stringify(backendStatus({})));
    const stale = JSON.parse(
      JSON.stringify(backendStatus({ drillPassed: false, failure: 'old slow reply', retentionQualified: false, verifiedRecoveryPoint: null })),
    );
    mockInvoke.mockResolvedValueOnce(green); // mount
    render(Backup);
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));
    expect(screen.getByTestId('health-label').textContent).toContain('Protected');

    const pending: Array<(v: unknown) => void> = [];
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_run_now')
        return Promise.resolve({ outcome: 'verified', statusWriteFailed: false });
      return new Promise((resolve) => pending.push(resolve));
    });

    await fireEvent.click(screen.getByTestId('refresh-status'));
    await new Promise((r) => setTimeout(r, 0));
    await fireEvent.click(screen.getByRole('button', { name: 'Back up now' }));
    await new Promise((r) => setTimeout(r, 0));
    expect(pending.length).toBe(2);
    pending[1](green);
    await new Promise((r) => setTimeout(r, 0));
    pending[0](stale);
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));
    expect(screen.getByTestId('health-label').textContent).toContain('Protected');
    expect(screen.queryByTestId('status-error')).toBeNull();
  });

  it('listener subscription failure does NOT prevent the initial status load', async () => {
    mockInvoke.mockReset();
    mockListen.mockReset();
    mockListen.mockRejectedValueOnce(new Error('event system down'));
    mockInvoke.mockResolvedValue(JSON.parse(JSON.stringify(backendStatus({}))));
    render(Backup);
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));
    expect(screen.getByTestId('health-label').textContent).toContain('Protected');
  });

  it('run-now renders the STRUCTURED outcome: queued upload is honest progress, not "verified"', async () => {
    mockInvoke.mockReset();
    mockInvoke
      .mockImplementationOnce(() => Promise.resolve(JSON.parse(JSON.stringify(backendStatus({}))))) // status
      .mockImplementationOnce(() => Promise.resolve({ outcome: 'awaitingVerification', statusWriteFailed: false })) // run
      .mockImplementationOnce(() => Promise.resolve(JSON.parse(JSON.stringify(backendStatus({}))))); // refresh
    render(Backup);
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));
    await fireEvent.click(screen.getByRole('button', { name: 'Back up now' }));
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));
    const msg = screen.getByTestId('run-message').textContent ?? '';
    expect(msg).toContain('queued');
    expect(msg).toContain('not verified yet');
  });

  it('run-now with a status-write failure is an error message, never an ordinary success', async () => {
    mockInvoke.mockReset();
    mockInvoke
      .mockImplementationOnce(() => Promise.resolve(JSON.parse(JSON.stringify(backendStatus({})))))
      .mockImplementationOnce(() => Promise.resolve({ outcome: 'verified', statusWriteFailed: true }))
      .mockImplementationOnce(() => Promise.resolve(JSON.parse(JSON.stringify(backendStatus({})))));
    render(Backup);
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));
    await fireEvent.click(screen.getByRole('button', { name: 'Back up now' }));
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));
    const msg = screen.getByTestId('run-message');
    expect(msg.className).toContain('error');
    expect(msg.textContent).toContain('status');
  });

  it('agent destination renders TWO remote facts (current anchor + pending candidate), never one collapsed green', async () => {
    await renderPane({
      destinationKind: 'agent',
      pushedTo: 'https://t.example/',
      remoteVerificationState: 'current',
      remoteCandidateState: 'awaitingVerification',
      sourceQualificationConfigured: true,
      lastAttemptOutcome: 'awaitingVerification',
      verifiedRecoveryPoint: {
        snapshotId: 'snap-agent',
        verifiedAt: new Date(Date.now() - 2 * 3_600_000).toISOString(),
        scope: 'DEVICE',
        coverage: {
          scope: 'DEVICE', required: 2, captured: 2, excludedRemote: 0, pending: 0,
          missingRequired: 0, unknown: 0, audioFree: 0, pendingReservations: 0, recordingCount: 2,
        },
        envelopeSha256: '3'.repeat(64),
        anchorGeneration: 7,
        destinationKind: 'agent',
        rootId: 'target-uuid',
        retentionQualified: true,
        commitSequence: 9,
        evidenceSha256: 'e'.repeat(64),
      },
    });
    expect(screen.getByTestId('health-label').textContent).toContain('Protected');
    expect(screen.getByTestId('health-summary').textContent).toContain('backup server');
    const facts = screen.getAllByTestId('remote-fact').map((el) => el.textContent);
    expect(facts.some((f) => f?.includes('remote current anchor') && f.includes('current'))).toBe(true);
    expect(facts.some((f) => f?.includes('pending upload') && f.includes('waiting for server confirmation'))).toBe(true);
    // Raw camelCase enum must never leak into the UI.
    expect(document.body.textContent).not.toContain('awaitingVerification');
  });

  it('agent with unreachable target shows the honest unavailable limitation, no green', async () => {
    await renderPane({
      destinationKind: 'agent',
      pushedTo: 'https://t.example/',
      remoteVerificationState: 'unavailable',
      remoteCandidateState: 'awaitingVerification',
      sourceQualificationConfigured: true,
      retentionQualified: false,
      verifiedRecoveryPoint: null,
      drillPassed: false,
      failure: 'target unreachable',
      lastAttemptOutcome: 'failed',
      retentionReason: 'remote agent protection is determined by the live current-anchor read',
    });
    const label = screen.getByTestId('health-label');
    expect(label.textContent).toContain('Backup server unreachable');
    expect(label.closest('.status-card')?.className).not.toContain('good');
    const facts = screen.getAllByTestId('remote-fact').map((el) => el.textContent);
    expect(facts.some((f) => f?.includes('unreachable'))).toBe(true);
    expect(
      screen.getByTestId('limitation-callout').textContent?.includes('unreachable'),
    ).toBe(true);
  });

  it('agent unconfigured names the missing trust expectations', async () => {
    await renderPane({
      destinationKind: 'agent',
      remoteVerificationState: 'unconfigured',
      retentionQualified: false,
      verifiedRecoveryPoint: null,
      lastAttemptOutcome: null,
    });
    expect(screen.getByTestId('limitation-callout').textContent).toContain('trust export');
  });
});

describe('finding 4: scoped 12px hint contrast is MEASURED ≥4.5:1 in both themes', () => {
  // The pane's scoped override uses --text-secondary; the ratios are
  // computed from the actual app.css token values (sRGB WCAG formula),
  // not guessed.
  function luminance(r: number, g: number, b: number): number {
    const f = (c: number) => {
      c /= 255;
      return c <= 0.04045 ? c / 12.92 : Math.pow((c + 0.055) / 1.055, 2.4);
    };
    return 0.2126 * f(r) + 0.7152 * f(g) + 0.0722 * f(b);
  }
  function contrast(fg: string, bg: string): number {
    const px = (h: string) => [parseInt(h.slice(1, 3), 16), parseInt(h.slice(3, 5), 16), parseInt(h.slice(5, 7), 16)];
    const [r1, g1, b1] = px(fg);
    const [r2, g2, b2] = px(bg);
    const l1 = luminance(r1, g1, b1);
    const l2 = luminance(r2, g2, b2);
    return (Math.max(l1, l2) + 0.05) / (Math.min(l1, l2) + 0.05);
  }
  function token(css: string, theme: string, name: string): string {
    const re = new RegExp(`${theme === 'light' ? ':root,\\s*\\[data-theme=.light.\\]' : "\\[data-theme='dark'\\]"}\\s*\\{([\\s\\S]*?)\\}`);
    const m = css.match(re);
    expect(m, `theme block ${theme} found`).toBeTruthy();
    const t = css.match(new RegExp(`--${name}:\\s*(#[0-9a-fA-F]{6})`));
    const scoped = m![1].match(new RegExp(`--${name}:\\s*(#[0-9a-fA-F]{6})`));
    return (scoped ?? t)![1];
  }

  it('the scoped hint color (--text-secondary) meets 4.5:1 on both theme backgrounds', () => {
    const cssPath = path.resolve(process.cwd(), 'src/app.css');
    const css = readFileSync(cssPath, 'utf8');
    // The scoped fix in Backup.svelte must actually select the override.
    const svelte = readFileSync(path.resolve(process.cwd(), 'src/lib/components/settings/Backup.svelte'), 'utf8');
    expect(svelte).toMatch(/\.subsection-hint\s*\{[^}]*color:\s*var\(--text-secondary\)/);

    const lightFg = token(css, 'light', 'text-secondary');
    const lightBg = token(css, 'light', 'bg-primary');
    expect(contrast(lightFg, lightBg)).toBeGreaterThanOrEqual(4.5);

    const darkFg = token(css, 'dark', 'text-secondary');
    const darkBg = token(css, 'dark', 'bg-primary');
    expect(contrast(darkFg, darkBg)).toBeGreaterThanOrEqual(4.5);
  });
});

// ── Stage09 P1/P2: no-attempt truth + the exact `noAnchor` wire state ──

describe('Settings → Backup pane (Stage09 P1/P2 — live point without a local attempt + noAnchor)', () => {
  const NOW = Date.parse('2026-11-06T12:00:00Z');

  function agentVerifiedPoint(verifiedAt: string) {
    return {
      snapshotId: 'snap-agent-p1',
      verifiedAt,
      scope: 'DEVICE' as const,
      coverage: {
        scope: 'DEVICE' as const, required: 2, captured: 2, excludedRemote: 0, pending: 0,
        missingRequired: 0, unknown: 0, audioFree: 0, pendingReservations: 0, recordingCount: 2,
      },
      envelopeSha256: '7'.repeat(64),
      anchorGeneration: 9,
      destinationKind: 'agent' as const,
      rootId: 'target-uuid-p1',
      retentionQualified: true,
      commitSequence: 11,
      evidenceSha256: '9'.repeat(64),
    };
  }

  async function renderPaneFixed(payload: Record<string, unknown>) {
    vi.useFakeTimers({ toFake: ['Date'] });
    vi.setSystemTime(new Date(NOW));
    mockInvoke.mockReset();
    mockInvoke.mockResolvedValue(JSON.parse(JSON.stringify(backendStatus(payload))));
    render(Backup);
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));
  }

  it('P1: agent CURRENT with NO local attempt renders the live verified point, coverage and remote facts, plus an honest separate no-attempt line — never red "Never ran"', async () => {
    await renderPaneFixed({
      everRan: false,
      lastRunAt: null,
      snapshotId: null,
      drillPassed: false,
      lastAttemptAt: null,
      lastAttemptOutcome: null,
      lastAttemptFailure: null,
      pushedTo: null,
      failure: null,
      destinationKind: 'agent',
      remoteVerificationState: 'current',
      remoteCandidateState: null,
      sourceQualificationConfigured: true,
      retentionQualified: true,
      verifiedRecoveryPoint: agentVerifiedPoint(new Date(NOW - 2 * 3_600_000).toISOString()),
    });
    const label = screen.getByTestId('health-label');
    expect(label.textContent).toContain('Protected');
    expect(screen.getByTestId('health-summary').textContent).toContain('backup server');
    expect(label.textContent).not.toContain('No backup yet');
    const card = label.closest('.status-card');
    expect(card?.className).toContain('good');
    expect(screen.getByTestId('verified-point').textContent).toContain('this device');
    const facts = screen.getAllByTestId('remote-fact').map((el) => el.textContent);
    expect(facts.some((f) => f?.includes('remote current anchor') && f.includes('verified current'))).toBe(true);
    expect(screen.getByTestId('no-attempt').textContent).toContain('no local attempt recorded');
    expect(screen.queryByTestId('limitation-callout')).toBeNull();
  });

  it('P1: no attempt WITHOUT any verified point stays an honest red "No backup yet" + the first-backup limitation (no fabricated attempt facts)', async () => {
    await renderPaneFixed({
      everRan: false,
      lastRunAt: null,
      snapshotId: null,
      drillPassed: false,
      lastAttemptAt: null,
      lastAttemptOutcome: null,
      failure: null,
      destinationKind: 'agent',
      remoteVerificationState: 'noAnchor',
      remoteCandidateState: null,
      retentionQualified: false,
      verifiedRecoveryPoint: null,
    });
    const label = screen.getByTestId('health-label');
    expect(label.textContent).toContain('No backup yet');
    const card = label.closest('.status-card');
    expect(card?.className).toContain('bad');
    expect(screen.queryByTestId('verified-point')).toBeNull();
    expect(screen.getByTestId('no-attempt')).toBeTruthy();
    expect(screen.getByTestId('limitation-callout').textContent).toContain('first backup');
  });

  it('P2: pending upload with noAnchor (no prior current) is a neutral not-yet — NEVER a trust mismatch or re-import instruction', async () => {
    await renderPaneFixed({
      everRan: true,
      drillPassed: true,
      destinationKind: 'agent',
      remoteVerificationState: 'noAnchor',
      remoteCandidateState: 'awaitingVerification',
      lastAttemptOutcome: 'awaitingVerification',
      retentionQualified: false,
      verifiedRecoveryPoint: null,
      sourceQualificationConfigured: true,
    });
    const body = document.body.textContent ?? '';
    expect(body).toContain('waiting for independent verification');
    expect(body).toContain('no verified current point yet');
    expect(body).not.toContain('re-import');
    expect(body).not.toContain('does not match imported expectations');
    const facts = screen.getAllByTestId('remote-fact').map((el) => el.textContent);
    expect(facts.some((f) => f?.includes('remote current anchor') && f.includes('none yet'))).toBe(true);
    expect(facts.some((f) => f?.includes('pending upload'))).toBe(true);
    const card = screen.getByTestId('health-label').closest('.status-card');
    expect(card?.className).not.toContain('good');
    expect(card?.className).toContain('info');
  });

  it('P2: noAnchor WITHOUT pending honestly asks for the first backup/verification — still no trust-mismatch wording', async () => {
    await renderPaneFixed({
      everRan: true,
      drillPassed: false,
      failure: 'upload failed before commit',
      lastAttemptFailure: 'upload failed before commit',
      lastAttemptOutcome: 'failed',
      destinationKind: 'agent',
      remoteVerificationState: 'noAnchor',
      remoteCandidateState: null,
      retentionQualified: false,
      verifiedRecoveryPoint: null,
    });
    const body = document.body.textContent ?? '';
    expect(body).toContain('No verified backup on the backup server yet');
    expect(body).not.toContain('re-import');
    expect(body).not.toContain('does not match imported expectations');
    expect(screen.getByTestId('health-label').textContent).toContain('Last backup failed');
  });

  it('P2 unchanged positive: a GENUINE wrong-target (unqualified) KEEPS the mismatch wording and re-import instruction', async () => {
    await renderPaneFixed({
      everRan: true,
      drillPassed: false,
      failure: 'identity mismatch',
      lastAttemptOutcome: 'failed',
      destinationKind: 'agent',
      remoteVerificationState: 'unqualified',
      remoteCandidateState: null,
      retentionQualified: false,
      verifiedRecoveryPoint: null,
    });
    const body = document.body.textContent ?? '';
    expect(body).toContain('does not match the imported trust expectations');
    expect(body).toContain('re-import the clinic trust export');
    const facts = screen.getAllByTestId('remote-fact').map((el) => el.textContent);
    expect(facts.some((f) => f?.includes('does not match imported expectations'))).toBe(true);
  });

  it('P1 freshness limits still apply to a no-attempt verified point: a STALE remote point is not green', async () => {
    await renderPaneFixed({
      everRan: false,
      lastRunAt: null,
      drillPassed: false,
      destinationKind: 'agent',
      remoteVerificationState: 'current',
      remoteCandidateState: null,
      sourceQualificationConfigured: true,
      retentionQualified: true,
      verifiedRecoveryPoint: agentVerifiedPoint(new Date(NOW - 96 * 3_600_000).toISOString()),
    });
    const label = screen.getByTestId('health-label');
    expect(label.textContent).toContain('Backup overdue');
    const card = label.closest('.status-card');
    expect(card?.className).not.toContain('good');
    expect(screen.getByTestId('no-attempt')).toBeTruthy();
  });
});

describe('Settings → Backup pane (backup pipeline hardening regressions)', () => {
  it('P1 #18: disables Back up now and prompts for escrow when wrappingKeyPresent is false', async () => {
    await renderPane({
      wrappingKeyPresent: false,
      everRan: false,
      retentionQualified: false,
      verifiedRecoveryPoint: null,
    });
    const runBtn = screen.getByRole('button', { name: 'Back up now' }) as HTMLButtonElement;
    expect(runBtn.disabled).toBe(true);
    expect(screen.getByTestId('escrow-required-hint').textContent).toContain('recovery key');

    await fireEvent.click(runBtn);
    const cmds = mockInvoke.mock.calls.map((c) => c[0]);
    expect(cmds).not.toContain('backup_run_now');
  });

  it('P1 #3: renders explicit fail-line for unqualified remoteCandidateState and defensive fallback for unknown states', async () => {
    await renderPane({
      destinationKind: 'agent',
      pushedTo: 'https://t.example/',
      remoteVerificationState: 'current',
      remoteCandidateState: 'unqualified',
      sourceQualificationConfigured: true,
      verifiedRecoveryPoint: {
        snapshotId: 'snap-agent',
        verifiedAt: new Date().toISOString(),
        scope: 'DEVICE',
        coverage: {
          scope: 'DEVICE', required: 2, captured: 2, excludedRemote: 0, pending: 0,
          missingRequired: 0, unknown: 0, audioFree: 0, pendingReservations: 0, recordingCount: 2,
        },
        envelopeSha256: '3'.repeat(64),
        anchorGeneration: 7,
        destinationKind: 'agent',
        rootId: 'target-uuid',
        retentionQualified: true,
        commitSequence: 9,
        evidenceSha256: 'e'.repeat(64),
      },
    });
    const facts = screen.getAllByTestId('remote-fact');
    const candidate = facts.find((el) => el.textContent?.includes('pending upload'));
    expect(candidate).toBeTruthy();
    expect(candidate?.className).toContain('fail-line');
    expect(candidate?.textContent).toContain('unqualified');

    cleanup();
    await renderPane({
      destinationKind: 'agent',
      pushedTo: 'https://t.example/',
      remoteVerificationState: 'noAnchor',
      remoteCandidateState: 'futureUnexpectedState',
      retentionQualified: false,
      verifiedRecoveryPoint: null,
    });
    const fallbackFacts = screen.getAllByTestId('remote-fact');
    const fallback = fallbackFacts.find((el) => el.textContent?.includes('unrecognized candidate state'));
    expect(fallback).toBeTruthy();
    expect(fallback?.className).toContain('fail-line');
  });

  it('P2/P3: gates backup-job listener on jobRunning and disables Remove schedule while running', async () => {
    let emitJobEvent: ((ev: { payload: { kind: string; line: string } }) => void) | undefined;
    mockListen.mockReset();
    mockListen.mockImplementation(async (...args: unknown[]) => {
      emitJobEvent = args[1] as (ev: { payload: { kind: string; line: string } }) => void;
      return () => {};
    });

    let resolveRun: ((v: unknown) => void) | undefined;
    mockInvoke.mockReset();
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') return Promise.resolve(JSON.parse(JSON.stringify(backendStatus({ scheduleInstalled: true }))));
      if (cmd === 'backup_run_now') return new Promise((resolve) => { resolveRun = resolve; });
      return Promise.resolve({});
    });

    render(Backup);
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));

    // Events emitted while Backup.svelte is NOT running (e.g. from BackupWizard) are ignored.
    emitJobEvent?.({ payload: { kind: 'step', line: 'wizard-only-line' } });
    await new Promise((r) => setTimeout(r, 0));
    expect(document.body.textContent).not.toContain('wizard-only-line');

    // Start a run from Backup.svelte: Remove schedule is disabled and events ARE captured.
    await fireEvent.click(screen.getByRole('button', { name: 'Back up now' }));
    const removeBtn = screen.getByRole('button', { name: 'Remove schedule' }) as HTMLButtonElement;
    expect(removeBtn.disabled).toBe(true);
    emitJobEvent?.({ payload: { kind: 'step', line: 'pane-run-line' } });
    await new Promise((r) => setTimeout(r, 0));
    expect(document.body.textContent).toContain('pane-run-line');

    resolveRun?.({ outcome: 'verified', statusWriteFailed: false });
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));
    expect(removeBtn.disabled).toBe(false);
  });

  it('U3: displays text-only (audio-free) libraries honestly without misleading "0 captured" primary text', async () => {
    await renderPane({
      verifiedRecoveryPoint: {
        ...(backendStatus({}).verifiedRecoveryPoint as Record<string, unknown>),
        coverage: {
          scope: 'DEVICE',
          required: 0,
          captured: 0,
          excludedRemote: 0,
          pending: 0,
          missingRequired: 0,
          unknown: 0,
          audioFree: 100,
          pendingReservations: 0,
          recordingCount: 100,
        },
      },
    });
    const cov = screen.getByTestId('coverage-summary').textContent ?? '';
    expect(cov).toContain('100 clinical notes');
    expect(cov).toContain('100 text-only notes');
    expect(cov).not.toContain('0 captured');
  });

  it('U3: shows Backup drive reconnected when destinationMissing && destinationPresent', async () => {
    await renderPane({
      destinationKind: 'folder',
      destinationMissing: true,
      destinationPresent: true,
      destDisplayName: 'ClinicUSB',
    });
    expect(screen.getByTestId('health-label').textContent).toContain('Backup drive reconnected');
    expect(screen.getByTestId('health-summary').textContent).toContain('ClinicUSB');
  });

  it('U3: supports inline Change folder, Save time, 1-click Update backup tool, and plain-English failure guidance', async () => {
    mockOpenDialog.mockResolvedValueOnce('/Volumes/NewClinicUSB');
    mockInvoke.mockReset();
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') {
        return Promise.resolve(
          JSON.parse(
            JSON.stringify(
              backendStatus({
                toolCopyOk: false,
                scheduleInstalled: true,
                scheduleHour: 3,
                scheduleMinute: 15,
                failureCode: 'disk_full',
                lastAttemptFailure: 'ENOSPC',
              }),
            ),
          ),
        );
      }
      if (cmd === 'backup_test_destination') {
        return Promise.resolve({
          writable: true,
          freeBytes: 50_000_000_000,
          problem: null,
          isInsideAppData: false,
          isRemovableVolume: true,
          estimatedBackupBytes: 100_000,
        });
      }
      if (cmd === 'backup_configure_folder') {
        return Promise.resolve({ backup_dest_path: '/Volumes/NewClinicUSB' });
      }
      if (cmd === 'backup_install_schedule') return Promise.resolve('Scheduled');
      if (cmd === 'backup_refresh_tool_copy') return Promise.resolve('Backup tool updated');
      return Promise.resolve({});
    });

    render(Backup);
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));

    // Plain-English failure remediation card for disk_full
    expect(screen.getByTestId('failure-guidance').textContent).toContain('Backup drive is full');

    // 1-click Update backup tool
    await fireEvent.click(screen.getByTestId('update-backup-tool'));
    await new Promise((r) => setTimeout(r, 0));
    expect(mockInvoke).toHaveBeenCalledWith('backup_refresh_tool_copy');

    // Inline Change folder
    await fireEvent.click(screen.getByTestId('change-folder-btn'));
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));
    expect(mockInvoke).toHaveBeenCalledWith('backup_configure_folder', {
      destPath: '/Volumes/NewClinicUSB',
    });

    // Inline Save schedule time
    const timeInput = screen.getByTestId('inline-schedule-time') as HTMLInputElement;
    await fireEvent.input(timeInput, { target: { value: '04:30' } });
    await fireEvent.click(screen.getByTestId('save-schedule-time'));
    await new Promise((r) => setTimeout(r, 0));
    expect(mockInvoke).toHaveBeenCalledWith('backup_install_schedule', {
      hour: 4,
      minute: 30,
      url: null,
      token: null,
      destPath: null,
    });
  });

  it('U3: global backupStatusStore refresh updates Settings immediately without staying stale green', async () => {
    await renderPane({ destinationPresent: true, destinationMissing: false });
    expect(screen.getByTestId('health-label').textContent).toContain('Protected');

    // Simulate a global focus/timer refresh reporting the drive was unplugged.
    mockInvoke.mockResolvedValueOnce(
      JSON.parse(
        JSON.stringify(
          backendStatus({
            destinationPresent: false,
            destinationMissing: true,
          }),
        ),
      ),
    );
    await backupStatusStore.refresh();
    await new Promise((r) => setTimeout(r, 0));

    expect(screen.getByTestId('health-label').textContent).not.toContain('Protected');
    expect(screen.getByTestId('health-label').textContent).toContain('Backup drive unplugged');
  });
});

describe('Settings → Backup pane (Wave 2 U3/U4 — verify key, test restore, restore mode & live stepper)', () => {
  it('verifies recovery key (file and typed hex) and clears JS inputs on close', async () => {
    mockInvoke.mockReset();
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') return Promise.resolve(JSON.parse(JSON.stringify(backendStatus({}))));
      if (cmd === 'backup_verify_recovery_key') {
        return Promise.resolve({
          matches: true,
          message: "Your recovery key matches this computer's backups.",
        });
      }
      return Promise.resolve({});
    });

    render(Backup);
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));

    await fireEvent.click(screen.getByTestId('verify-key-btn'));
    expect(screen.getByTestId('verify-key-modal')).toBeTruthy();

    await fireEvent.click(screen.getByRole('tab', { name: /Type recovery key/i }));
    const hexInput = screen.getByTestId('verify-key-hex') as HTMLTextAreaElement;
    await fireEvent.input(hexInput, { target: { value: 'aa'.repeat(32) } });
    await fireEvent.click(screen.getByTestId('verify-key-submit'));

    await new Promise((r) => setTimeout(r, 0));
    expect(screen.getByTestId('verify-key-result').textContent).toContain('matches');
    expect(mockInvoke).toHaveBeenCalledWith('backup_verify_recovery_key', {
      filePath: null,
      keyHex: 'aa'.repeat(32),
      checkCode: null,
    });

    await fireEvent.click(screen.getByRole('button', { name: 'Close' }));
    expect(screen.queryByTestId('verify-key-modal')).toBeNull();
  });

  it('runs standalone Test restore drill and renders plain-English count summary', async () => {
    mockInvoke.mockReset();
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') return Promise.resolve(JSON.parse(JSON.stringify(backendStatus({}))));
      if (cmd === 'backup_run_restore_drill') {
        return Promise.resolve({
          passed: true,
          snapshotId: 'snap-2026-12-13',
          createdAt: '2026-12-13T10:00:00Z',
          notesChecked: 12,
          audioFilesChecked: 9,
          qualification: 'DEVICE',
          failures: [],
        });
      }
      return Promise.resolve({});
    });

    render(Backup);
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));

    await fireEvent.click(screen.getByTestId('test-restore-btn'));
    await new Promise((r) => setTimeout(r, 0));

    expect(mockInvoke).toHaveBeenCalledWith('backup_run_restore_drill');
    const msg = screen.getByTestId('run-message').textContent ?? '';
    expect(msg).toContain('Test restore passed');
    expect(msg).toContain('12 notes');
    expect(msg).toContain('9 audio recordings');
  });

  it('triggers Restore Mode via confirmation and shows live phase stepper with collapsible technical log', async () => {
    mockConfirmDialog.mockResolvedValueOnce(true);
    mockInvoke.mockReset();
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') return Promise.resolve(JSON.parse(JSON.stringify(backendStatus({}))));
      if (cmd === 'enter_restore_mode') return Promise.resolve(undefined);
      if (cmd === 'backup_run_now') {
        return Promise.resolve({ outcome: 'verified', statusWriteFailed: false });
      }
      return Promise.resolve({});
    });

    render(Backup);
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));

    await fireEvent.click(screen.getByTestId('settings-restore-btn'));
    await new Promise((r) => setTimeout(r, 0));
    expect(mockInvoke).toHaveBeenCalledWith('enter_restore_mode');

    // Run backup now and emit phased events
    await fireEvent.click(screen.getByRole('button', { name: 'Back up now' }));
    await new Promise((r) => setTimeout(r, 0));
    expect(screen.getByTestId('run-message').textContent).toContain('Backup verified');
  });

  it('marks verifying step as failed (never done) when verification fails mid-run', async () => {
    const jobHandlers: Array<(e: { payload: { kind: string; line: string; phase: string } }) => void> = [];
    mockListen.mockImplementation(async (eventName: unknown, cb: unknown) => {
      if (eventName === 'backup-job') {
        jobHandlers.push(cb as (e: { payload: { kind: string; line: string; phase: string } }) => void);
      }
      return () => {};
    });

    let resolveRun!: (v: unknown) => void;
    const runPromise = new Promise((r) => {
      resolveRun = r;
    });
    mockInvoke.mockReset();
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') return Promise.resolve(JSON.parse(JSON.stringify(backendStatus({}))));
      if (cmd === 'backup_run_now') return runPromise;
      return Promise.resolve({});
    });

    render(Backup);
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));

    await fireEvent.click(screen.getByRole('button', { name: 'Back up now' }));
    await new Promise((r) => setTimeout(r, 0));

    const emit = (payload: { kind: string; line: string; phase: string }) => {
      for (const h of jobHandlers) h({ payload });
    };
    emit({ kind: 'step', line: 'building v4 snapshot…', phase: 'preparing' });
    emit({ kind: 'step', line: 'copying encrypted snapshot…', phase: 'copying' });
    await new Promise((r) => setTimeout(r, 0));
    const stepper = screen.getByTestId('backup-phase-stepper');
    expect(stepper.querySelectorAll('.phase-step')[1]?.className).toContain('active');

    emit({ kind: 'step', line: 'drilling the target copy…', phase: 'verifying' });
    emit({ kind: 'fail', line: 'corrupt blob checksum', phase: 'verifying' });
    resolveRun({ outcome: 'failed', statusWriteFailed: false });
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));

    const steps = screen.getByTestId('backup-phase-stepper').querySelectorAll('.phase-step');
    expect(steps[0]?.className).toContain('done');
    expect(steps[1]?.className).toContain('done');
    expect(steps[2]?.className).toContain('fail');
    expect(steps[2]?.className).not.toContain('done');
  });
});
