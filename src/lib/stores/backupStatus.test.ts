import { afterEach, describe, expect, it, vi } from 'vitest';
import { backupStatusStore } from './backupStatus.svelte';
import type { BackupStatus } from '../api/backup';

const mockGetBackupStatus = vi.fn();

vi.mock('../api/backup', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api/backup')>();
  return {
    ...actual,
    getBackupStatus: () => mockGetBackupStatus(),
  };
});

function sampleStatus(over: Partial<BackupStatus> = {}): BackupStatus {
  return {
    everRan: true,
    lastRunAt: new Date().toISOString(),
    snapshotId: 'snap-1',
    drillPassed: true,
    stale: false,
    failure: null,
    pushedTo: '/Volumes/USB',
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
    verifiedRecoveryPoint: null,
    retentionReason: null,
    lastAttemptOutcome: 'verified',
    remoteVerificationState: 'notApplicable',
    remoteCandidateState: null,
    sourceQualificationConfigured: false,
    hasAppendToken: false,
    destPath: '/Volumes/USB',
    destDisplayName: 'USB',
    targetUrl: null,
    scheduleHour: 2,
    scheduleMinute: 0,
    failureCode: null,
    recoveryDomain: null,
    ...over,
  };
}

afterEach(() => {
  backupStatusStore.reset();
  mockGetBackupStatus.mockReset();
});

describe('backupStatusStore', () => {
  it('drops previously cached status on refresh failure (Stage07 honesty)', async () => {
    mockGetBackupStatus.mockResolvedValueOnce(sampleStatus());
    await backupStatusStore.refresh();
    expect(backupStatusStore.status?.destDisplayName).toBe('USB');
    expect(backupStatusStore.error).toBeNull();

    mockGetBackupStatus.mockRejectedValueOnce({ kind: 'Config', message: 'disk unreadable' });
    await backupStatusStore.refresh();
    expect(backupStatusStore.status).toBeNull();
    expect(backupStatusStore.error).toContain('disk unreadable');
  });

  it('ignores out-of-order stale refresh replies', async () => {
    let resolveFirst!: (v: BackupStatus) => void;
    let resolveSecond!: (v: BackupStatus) => void;
    mockGetBackupStatus
      .mockImplementationOnce(() => new Promise((r) => (resolveFirst = r)))
      .mockImplementationOnce(() => new Promise((r) => (resolveSecond = r)));

    const p1 = backupStatusStore.refresh();
    const p2 = backupStatusStore.refresh();

    resolveSecond(sampleStatus({ destDisplayName: 'NewerDrive' }));
    await p2;
    expect(backupStatusStore.status?.destDisplayName).toBe('NewerDrive');

    resolveFirst(sampleStatus({ destDisplayName: 'StaleDrive' }));
    await p1;
    expect(backupStatusStore.status?.destDisplayName).toBe('NewerDrive');
  });
});
