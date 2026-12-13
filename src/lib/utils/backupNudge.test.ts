import { beforeEach, describe, expect, it } from 'vitest';
import {
  BANNER_SNOOZE_DAYS,
  LEGACY_NUDGE_KEY,
  ONBOARDING_SNOOZE_DAYS,
  ONBOARDING_SNOOZE_NEW_RECORDINGS,
  clearBackupNudgeSnooze,
  isBackupConfigured,
  shouldShowSetupNudge,
  snoozeBackupNudge,
} from './backupNudge';
import type { BackupStatus } from '../api/backup';

const DAY_MS = 24 * 3_600_000;

function unconfiguredStatus(over: Partial<BackupStatus> = {}): BackupStatus {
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
    toolCopyOk: false,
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
    ...over,
  };
}

beforeEach(() => {
  localStorage.clear();
  clearBackupNudgeSnooze();
});

describe('backupNudge snooze logic', () => {
  it('onboarding snooze re-surfaces after +3 new recordings or 7 days (respecting baseline count)', () => {
    const t0 = Date.parse('2026-12-01T10:00:00Z');
    // Existing user already has 5 recordings when snoozing.
    snoozeBackupNudge('onboarding', 5, t0);

    // Still hidden immediately and at +2 recordings.
    expect(shouldShowSetupNudge(unconfiguredStatus(), 5, t0 + DAY_MS)).toBe(false);
    expect(shouldShowSetupNudge(unconfiguredStatus(), 7, t0 + DAY_MS)).toBe(false);

    // Re-surfaces at +3 new recordings (5 + 3 = 8).
    expect(
      shouldShowSetupNudge(unconfiguredStatus(), 5 + ONBOARDING_SNOOZE_NEW_RECORDINGS, t0 + DAY_MS),
    ).toBe(true);

    // Re-surfaces after 7 days even with 0 new recordings.
    expect(
      shouldShowSetupNudge(unconfiguredStatus(), 5, t0 + ONBOARDING_SNOOZE_DAYS * DAY_MS),
    ).toBe(true);
  });

  it('banner dismiss snoozes for 14 days and migrates legacy permanent key', () => {
    const t0 = Date.parse('2026-12-01T10:00:00Z');
    localStorage.setItem(LEGACY_NUDGE_KEY, '1');
    // Migrated at t0 → hidden during the 14-day window, re-surfaces after.
    expect(shouldShowSetupNudge(unconfiguredStatus(), 10, t0)).toBe(false);
    expect(localStorage.getItem(LEGACY_NUDGE_KEY)).toBeNull();
    expect(
      shouldShowSetupNudge(unconfiguredStatus(), 10, t0 + BANNER_SNOOZE_DAYS * DAY_MS),
    ).toBe(true);
  });

  it('separates setup nudges from configured-backup health alerts', () => {
    const configured = unconfiguredStatus({
      destinationKind: 'folder',
      wrappingKeyPresent: true,
    });
    expect(isBackupConfigured(configured)).toBe(true);
    expect(shouldShowSetupNudge(configured, 0)).toBe(false);
  });
});
