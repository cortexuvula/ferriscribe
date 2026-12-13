// @vitest-environment jsdom
import { cleanup, render, screen, fireEvent, waitFor } from '@testing-library/svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { BackupStatus } from '../api/backup';
import { readBackupNudgeSnooze, snoozeBackupNudge } from '../utils/backupNudge';

const mockNavigateTo = vi.fn();
const mockCountRecordings = vi.fn<() => Promise<number>>(async () => 100);

vi.mock('../stores/settingsNav.svelte', () => ({
  settingsNav: {
    navigateTo: (...args: unknown[]) => mockNavigateTo(...args),
  },
}));

vi.mock('../api/recordings', async () => {
  const actual = await vi.importActual<typeof import('../api/recordings')>('../api/recordings');
  return {
    ...actual,
    countRecordings: (...args: unknown[]) => mockCountRecordings(...(args as [])),
  };
});

import BackupSetupNudge from './BackupSetupNudge.svelte';
import StepBackup from './onboarding/StepBackup.svelte';
import { backupStatusStore } from '../stores/backupStatus.svelte';
import { recordings } from '../stores/recordings.svelte';

function unconfiguredStatus(): BackupStatus {
  return {
    everRan: false,
    lastRunAt: null,
    snapshotId: null,
    drillPassed: false,
    stale: true,
    failure: null,
    pushedTo: null,
    wrappingKeyPresent: false,
    scheduleInstalled: false,
    toolCopyOk: true,
    scheduleSupported: true,
    destinationKind: 'local-only',
    destinationPresent: false,
    destinationMissing: false,
    coverageQualification: null,
    retentionQualified: false,
    lastAttemptAt: null,
    lastAttemptFailure: null,
    verifiedRecoveryPoint: null,
    retentionReason: null,
    lastAttemptOutcome: null,
    remoteVerificationState: 'notApplicable',
    remoteCandidateState: null,
    sourceQualificationConfigured: false,
    hasAppendToken: false,
    destPath: null,
    destDisplayName: null,
    targetUrl: null,
    scheduleHour: null,
    scheduleMinute: null,
    failureCode: null,
    recoveryDomain: null,
  };
}

beforeEach(() => {
  localStorage.clear();
  mockNavigateTo.mockReset();
  mockCountRecordings.mockReset();
  mockCountRecordings.mockResolvedValue(100);
  backupStatusStore.reset();
  recordings.list = [];
  recordings.activeTotal = null;
});

afterEach(() => {
  cleanup();
  backupStatusStore.reset();
  localStorage.clear();
});

describe('BackupSetupNudge — authoritative count + reactive re-evaluation', () => {
  it('re-surfaces at baseline +3 recordings using authoritative activeTotal even when paginated list stays at 50', async () => {
    const now = Date.now();
    // Onboarding snooze recorded baseline = 100 authoritative recordings.
    snoozeBackupNudge('onboarding', 100, now);

    backupStatusStore.status = unconfiguredStatus();
    // Simulate paginated first page (PAGE_SIZE = 50) while DB has 100 total active recordings.
    recordings.list = Array.from({ length: 50 }, (_, i) => ({
      id: `rec-${i}`,
      created_at: new Date().toISOString(),
      title: `Visit ${i}`,
      duration_seconds: 60,
      has_soap_note: true,
      has_transcript: true,
      has_audio: false,
    })) as never;
    recordings.activeTotal = 100;

    render(BackupSetupNudge);
    expect(screen.queryByTestId('backup-setup-nudge')).toBeNull();

    // 1 and 2 new recordings: still snoozed.
    recordings.activeTotal = 101;
    await Promise.resolve();
    expect(screen.queryByTestId('backup-setup-nudge')).toBeNull();

    recordings.activeTotal = 102;
    await Promise.resolve();
    expect(screen.queryByTestId('backup-setup-nudge')).toBeNull();

    // 3rd new recording (100 -> 103) while paginated recordings.list.length stays 50:
    // nudge must re-surface immediately without remounting!
    recordings.activeTotal = 103;
    const nudge = await screen.findByTestId('backup-setup-nudge');
    expect(nudge.textContent).toContain('only on this machine');

    // Dismissing stores authoritative baseline 103 (NOT paginated 50) and hides immediately.
    await fireEvent.click(screen.getByLabelText('Dismiss backup reminder'));
    expect(screen.queryByTestId('backup-setup-nudge')).toBeNull();
    expect(readBackupNudgeSnooze()?.recordingCountAtSnooze).toBe(103);
  });

  it('hides reactively as soon as backupStatusStore reports backup configured', async () => {
    backupStatusStore.status = unconfiguredStatus();
    recordings.activeTotal = 10;

    render(BackupSetupNudge);
    expect(screen.getByTestId('backup-setup-nudge')).toBeTruthy();

    backupStatusStore.status = {
      ...unconfiguredStatus(),
      destinationKind: 'folder',
      wrappingKeyPresent: true,
    };
    await Promise.resolve();
    expect(screen.queryByTestId('backup-setup-nudge')).toBeNull();
  });

  it('hides immediately when delayed onboarding countRecordings resolves after BackupSetupNudge already mounted', async () => {
    let resolveCount!: (n: number) => void;
    const delayedCount = new Promise<number>((resolve) => {
      resolveCount = resolve;
    });
    mockCountRecordings.mockReturnValueOnce(delayedCount);

    backupStatusStore.status = unconfiguredStatus();
    recordings.activeTotal = 100;

    // 1. User clicks "Remind me later" in onboarding; onFinish commits immediately
    // while countRecordings() is still in flight.
    const onFinish = vi.fn(async () => true);
    render(StepBackup, {
      props: {
        onFinish,
        onBack: vi.fn(),
        finishing: false,
        finishError: null,
      },
    });
    await fireEvent.click(screen.getByRole('button', { name: 'Remind me later' }));
    await waitFor(() => expect(onFinish).toHaveBeenCalledTimes(1));

    // 2. Main app mounts BackupSetupNudge BEFORE countRecordings() resolves:
    // no snooze has been written yet so the nudge renders initially.
    render(BackupSetupNudge);
    expect(screen.getByTestId('backup-setup-nudge')).toBeTruthy();

    // 3. Delayed countRecordings() resolves -> StepBackup writes the snooze and
    // BackupSetupNudge must reactively hide without remounting!
    resolveCount(100);
    await waitFor(() => {
      expect(screen.queryByTestId('backup-setup-nudge')).toBeNull();
    });
    expect(readBackupNudgeSnooze()?.source).toBe('onboarding');
    expect(readBackupNudgeSnooze()?.recordingCountAtSnooze).toBe(100);
  });
});
