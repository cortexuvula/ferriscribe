import type { BackupStatus } from '../api/backup';

export const LEGACY_NUDGE_KEY = 'ferriscribe-backup-nudge-dismissed';
export const SNOOZE_NUDGE_KEY = 'ferriscribe-backup-nudge-snooze';

export const ONBOARDING_SNOOZE_DAYS = 7;
export const ONBOARDING_SNOOZE_NEW_RECORDINGS = 3;
export const BANNER_SNOOZE_DAYS = 14;

const DAY_MS = 24 * 3_600_000;

const snoozeListeners = new Set<() => void>();

function notifySnoozeListeners(): void {
  for (const listener of snoozeListeners) {
    try {
      listener();
    } catch {
      // Never let one subscriber break others.
    }
  }
}

/** Subscribe to in-app snooze writes/clears so mounted setup nudges react
 *  immediately (for example when onboarding finishes before its async
 *  recording-count lookup resolves). */
export function onBackupNudgeSnoozeChange(listener: () => void): () => void {
  snoozeListeners.add(listener);
  return () => {
    snoozeListeners.delete(listener);
  };
}

export interface BackupNudgeSnooze {
  source: 'onboarding' | 'banner' | 'legacy';
  snoozedAt: number;
  recordingCountAtSnooze: number;
  days: number;
}

/**
 * True when the clinician has configured an off-device backup destination
 * (folder or backup server) or initialized a recovery key for off-device use.
 * Health alerts for configured backups are strictly separate from unconfigured
 * setup nudges and are NEVER suppressed by snoozing the setup nudge.
 */
export function isBackupConfigured(status: BackupStatus): boolean {
  return status.destinationKind !== 'local-only' || status.wrappingKeyPresent;
}

export function readBackupNudgeSnooze(now: number = Date.now()): BackupNudgeSnooze | null {
  try {
    const raw = localStorage.getItem(SNOOZE_NUDGE_KEY);
    if (raw) {
      const parsed = JSON.parse(raw) as Partial<BackupNudgeSnooze>;
      if (
        typeof parsed.snoozedAt === 'number' &&
        Number.isFinite(parsed.snoozedAt) &&
        typeof parsed.days === 'number' &&
        Number.isFinite(parsed.days) &&
        parsed.days > 0
      ) {
        return {
          source:
            parsed.source === 'onboarding' || parsed.source === 'banner'
              ? parsed.source
              : 'legacy',
          snoozedAt: parsed.snoozedAt,
          recordingCountAtSnooze:
            typeof parsed.recordingCountAtSnooze === 'number' &&
            Number.isFinite(parsed.recordingCountAtSnooze) &&
            parsed.recordingCountAtSnooze >= 0
              ? parsed.recordingCountAtSnooze
              : 0,
          days: parsed.days,
        };
      }
    }
    // Migrate legacy permanent dismissal once into a 14-day snooze starting now
    // so existing users aren't immediately spammed while avoiding permanent silence.
    if (localStorage.getItem(LEGACY_NUDGE_KEY)) {
      const migrated: BackupNudgeSnooze = {
        source: 'legacy',
        snoozedAt: now,
        recordingCountAtSnooze: 0,
        days: BANNER_SNOOZE_DAYS,
      };
      localStorage.setItem(SNOOZE_NUDGE_KEY, JSON.stringify(migrated));
      localStorage.removeItem(LEGACY_NUDGE_KEY);
      return migrated;
    }
  } catch {
    // Ignore restricted storage environments.
  }
  return null;
}

export function snoozeBackupNudge(
  source: 'onboarding' | 'banner',
  currentRecordingCount: number,
  now: number = Date.now(),
): void {
  const safeCount =
    Number.isFinite(currentRecordingCount) && currentRecordingCount > 0
      ? Math.floor(currentRecordingCount)
      : 0;
  const payload: BackupNudgeSnooze = {
    source,
    snoozedAt: now,
    recordingCountAtSnooze: safeCount,
    days: source === 'onboarding' ? ONBOARDING_SNOOZE_DAYS : BANNER_SNOOZE_DAYS,
  };
  try {
    localStorage.setItem(SNOOZE_NUDGE_KEY, JSON.stringify(payload));
    localStorage.removeItem(LEGACY_NUDGE_KEY);
  } catch {
    // Ignore storage failures in restricted contexts.
  }
  notifySnoozeListeners();
}

export function clearBackupNudgeSnooze(): void {
  try {
    localStorage.removeItem(SNOOZE_NUDGE_KEY);
    localStorage.removeItem(LEGACY_NUDGE_KEY);
  } catch {
    // Ignore storage failures.
  }
  notifySnoozeListeners();
}

/**
 * Determine whether the unconfigured-backup setup nudge should be shown on
 * RecordTab. Returns `false` if backup is already configured (configured
 * backups use the global health alert banner instead) or if an active snooze
 * window has not expired yet.
 */
export function shouldShowSetupNudge(
  status: BackupStatus,
  currentRecordingCount: number,
  now: number = Date.now(),
): boolean {
  // Configured backups (folder/agent, or already escrowed) are monitored by
  // BackupHealthBanner + StatusBar, not the first-time setup nudge.
  if (isBackupConfigured(status)) return false;

  const snooze = readBackupNudgeSnooze(now);
  if (!snooze) return true;

  const elapsedMs = now - snooze.snoozedAt;
  if (elapsedMs >= snooze.days * DAY_MS) return true;

  if (
    snooze.source === 'onboarding' &&
    currentRecordingCount - snooze.recordingCountAtSnooze >= ONBOARDING_SNOOZE_NEW_RECORDINGS
  ) {
    return true;
  }

  return false;
}
