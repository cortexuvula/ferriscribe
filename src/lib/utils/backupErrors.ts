export type BackupRemediationAction =
  | 'run-now'
  | 'pick-folder'
  | 'open-settings'
  | 'update-tool';

export interface BackupFailureGuidance {
  title: string;
  guidance: string;
  actionKind?: BackupRemediationAction;
  actionLabel?: string;
}

/**
 * Map a backend `failureCode` (never interpolating untrusted raw error text in
 * primary headlines) into calm, plain-English remediation for clinicians.
 */
export function describeBackupFailure(
  failureCode: string | null | undefined,
  destDisplayName?: string | null,
): BackupFailureGuidance {
  const drive = destDisplayName ? `“${destDisplayName}”` : 'your backup drive';
  switch (failureCode) {
    case 'destination_missing':
      return {
        title: `Backup drive ${destDisplayName ? `“${destDisplayName}” ` : ''}not connected`,
        guidance: `Plug in ${drive} (or choose another backup folder) and run Back up now.`,
        actionKind: 'run-now',
        actionLabel: 'Back up now',
      };
    case 'already_running':
      return {
        title: 'Another backup was already in progress',
        guidance: 'Wait a moment for the running backup to finish, then check status again.',
        actionKind: 'open-settings',
        actionLabel: 'Check status',
      };
    case 'disk_full':
      return {
        title: 'Backup drive is full',
        guidance: `Free up space on ${drive} or choose a larger drive for your backups.`,
        actionKind: 'pick-folder',
        actionLabel: 'Choose another folder',
      };
    case 'permission_denied':
      return {
        title: `FerriScribe cannot write to ${drive}`,
        guidance: `Check that ${drive} is not read-only and that FerriScribe has folder access in your system privacy settings.`,
        actionKind: 'pick-folder',
        actionLabel: 'Choose another folder',
      };
    case 'auth_failed':
      return {
        title: 'Backup server access token was rejected',
        guidance: 'Your backup server credentials may have been rotated. Update the append token in Backup Settings.',
        actionKind: 'open-settings',
        actionLabel: 'Open Backup Settings',
      };
    case 'qualification_mismatch':
      return {
        title: 'Backup server trust settings need an update',
        guidance: 'Ask your clinic IT administrator for a fresh trust export file and import it in Backup Settings.',
        actionKind: 'open-settings',
        actionLabel: 'Open Backup Settings',
      };
    case 'server_unreachable':
      return {
        title: 'Could not reach the backup server',
        guidance: 'Check your clinic network or VPN connection, then try Back up now again.',
        actionKind: 'run-now',
        actionLabel: 'Try again',
      };
    case 'key_missing':
      return {
        title: 'Backup recovery key is not set up yet',
        guidance: 'Generate and print your recovery key in Backup Settings before running a backup.',
        actionKind: 'open-settings',
        actionLabel: 'Set up recovery key',
      };
    case 'io_error':
      return {
        title: `Could not finish writing to ${drive}`,
        guidance: `Make sure ${drive} stayed firmly connected during the backup, then try Back up now again.`,
        actionKind: 'run-now',
        actionLabel: 'Back up now',
      };
    default:
      return {
        title: 'Last backup did not complete',
        guidance: 'Try running Back up now. If it fails again, expand Technical details in Backup Settings.',
        actionKind: 'run-now',
        actionLabel: 'Back up now',
      };
  }
}

/**
 * Format byte sizes in plain human units (never showing "0 GB free" when
 * hundreds of megabytes remain).
 */
export function formatBytesHuman(bytes: number | null | undefined): string {
  if (bytes == null || !Number.isFinite(bytes) || bytes < 0) return 'unknown size';
  if (bytes < 1024 * 1024) {
    const kb = Math.max(1, Math.round(bytes / 1024));
    return bytes === 0 ? '0 MB' : `${kb} KB`;
  }
  const mb = bytes / (1024 * 1024);
  if (mb < 1024) {
    return `${Math.round(mb)} MB`;
  }
  const gb = bytes / (1024 * 1024 * 1024);
  if (gb < 100) {
    return `${gb.toFixed(1)} GB`;
  }
  return `${Math.round(gb)} GB`;
}
