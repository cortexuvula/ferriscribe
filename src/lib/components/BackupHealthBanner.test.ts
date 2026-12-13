// @vitest-environment jsdom
import { cleanup, render, screen, fireEvent, waitFor } from '@testing-library/svelte';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { BackupStatus } from '../api/backup';

const mockRunBackupNow = vi.fn();
const mockGetBackupStatus = vi.fn();

vi.mock('../api/backup', async () => {
  const actual = await vi.importActual<typeof import('../api/backup')>('../api/backup');
  return {
    ...actual,
    runBackupNow: (...args: unknown[]) => mockRunBackupNow(...args),
    getBackupStatus: (...args: unknown[]) => mockGetBackupStatus(...args),
  };
});

import BackupHealthBanner from './BackupHealthBanner.svelte';
import { backupStatusStore } from '../stores/backupStatus.svelte';

function makeStatus(over: Partial<BackupStatus> = {}): BackupStatus {
  return {
    everRan: true,
    lastRunAt: new Date().toISOString(),
    snapshotId: 'snap-1',
    drillPassed: true,
    stale: false,
    failure: null,
    pushedTo: '/Volumes/ClinicUSB',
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
      snapshotId: 'snap-1',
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
      anchorGeneration: 1,
      destinationKind: 'folder',
      rootId: 'root-1',
      retentionQualified: true,
      commitSequence: 1,
      evidenceSha256: null,
    },
    retentionReason: null,
    lastAttemptOutcome: 'verified',
    remoteVerificationState: 'notApplicable',
    remoteCandidateState: null,
    sourceQualificationConfigured: false,
    hasAppendToken: false,
    destPath: '/Volumes/ClinicUSB',
    destDisplayName: 'ClinicUSB',
    targetUrl: null,
    scheduleHour: 2,
    scheduleMinute: 0,
    failureCode: null,
    recoveryDomain: null,
    ...over,
  };
}

afterEach(() => {
  cleanup();
  backupStatusStore.reset();
  mockRunBackupNow.mockReset();
  mockGetBackupStatus.mockReset();
});

describe('BackupHealthBanner — structured BackupJobResult handling', () => {
  it('keeps an explicit warning visible when statusWriteFailed is true even if live anchor refresh is fresh', async () => {
    // Initially reconnected drive -> banner shows Back up now.
    backupStatusStore.status = makeStatus({
      destinationPresent: true,
      destinationMissing: true,
    });
    mockRunBackupNow.mockResolvedValueOnce({
      outcome: 'verified',
      statusWriteFailed: true,
    });
    // Live anchor readback looks fresh & healthy (`needsAttention === false`).
    mockGetBackupStatus.mockResolvedValueOnce(
      makeStatus({
        destinationPresent: true,
        destinationMissing: false,
      }),
    );

    render(BackupHealthBanner);
    const btn = screen.getByRole('button', { name: 'Back up now' });
    await fireEvent.click(btn);

    await waitFor(() => {
      const banner = screen.getByTestId('backup-health-banner');
      expect(banner.textContent).toContain('Backup status not saved');
      expect(banner.textContent).toContain('saving its status failed');
    });

    // Dismissing clears the status-write warning cleanly.
    await fireEvent.click(screen.getByLabelText('Dismiss backup notice for this session'));
    expect(screen.queryByTestId('backup-health-banner')).toBeNull();
  });

  it('surfaces a skipped run notice instead of disappearing silently', async () => {
    backupStatusStore.status = makeStatus({
      destinationPresent: true,
      destinationMissing: true,
    });
    mockRunBackupNow.mockResolvedValueOnce({
      outcome: 'skipped',
      statusWriteFailed: false,
    });
    mockGetBackupStatus.mockResolvedValueOnce(
      makeStatus({ destinationPresent: true, destinationMissing: false }),
    );

    render(BackupHealthBanner);
    await fireEvent.click(screen.getByRole('button', { name: 'Back up now' }));

    await waitFor(() => {
      const banner = screen.getByTestId('backup-health-banner');
      expect(banner.textContent).toContain('Backup skipped');
      expect(banner.textContent).toContain('already running');
    });
  });

  it('clears the banner cleanly after a verified run with statusWriteFailed=false', async () => {
    backupStatusStore.status = makeStatus({
      destinationPresent: true,
      destinationMissing: true,
    });
    mockRunBackupNow.mockResolvedValueOnce({
      outcome: 'verified',
      statusWriteFailed: false,
    });
    mockGetBackupStatus.mockResolvedValueOnce(
      makeStatus({ destinationPresent: true, destinationMissing: false }),
    );

    render(BackupHealthBanner);
    await fireEvent.click(screen.getByRole('button', { name: 'Back up now' }));

    await waitFor(() => {
      expect(screen.queryByTestId('backup-health-banner')).toBeNull();
    });
  });
});
