import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import type { AppConfig } from '../types';

/** Public aggregate coverage (camelCase mirror of the Rust DTO). */
export interface CoverageSummary {
  scope: 'DEVICE' | 'LIBRARY' | 'DB_ONLY';
  required: number;
  captured: number;
  excludedRemote: number;
  pending: number;
  missingRequired: number;
  unknown: number;
  audioFree: number;
  pendingReservations: number;
  recordingCount: number;
}

/** The LAST VERIFIED RECOVERY POINT (Stage04 B1b2) — derived by the
 *  backend from the LIVE authenticated anchor state of the current
 *  destination root, never from a copied status file. Stage07 B2b2: an
 *  `agent` destinationKind is a remote current anchor; commitSequence
 *  and evidenceSha256 bind the target's monotonic commit and the
 *  verifier's drill evidence. */
export interface VerifiedRecoveryPoint {
  snapshotId: string;
  verifiedAt: string;
  scope: 'DEVICE' | 'LIBRARY';
  coverage: CoverageSummary;
  envelopeSha256: string;
  anchorGeneration: number;
  destinationKind: 'local' | 'folder' | 'agent';
  rootId: string;
  retentionQualified: boolean;
  /** Stage07 B2b2 — always present on the wire (null only where the
   *  destination genuinely carries no such fact, e.g. local/folder
   *  evidence digests). */
  commitSequence: number | null;
  evidenceSha256: string | null;
}

/** The remote current-anchor state for agent destinations (Stage07
 *  B2b2), from the LIVE bounded append-credential readback. Stage09 P2
 *  adds the exact additive `noAnchor`: an authenticated reply with no
 *  same-scope anchor yet — a neutral "not yet" state, NOT a trust
 *  mismatch (`unqualified` stays reserved for genuine
 *  identity/contradiction refusals). */
export type RemoteVerificationState =
  | 'notApplicable'
  | 'unconfigured'
  | 'unavailable'
  | 'noAnchor'
  | 'unqualified'
  | 'current';

/** Durable pending-candidate state — TWO facts alongside the verified
 *  point: a newer upload may await verification while the older anchor
 *  is still the live current one. `'unqualified'` surfaces a candidate
 *  contradiction/refusal instead of dropping it silently. */
export type RemoteCandidateState =
  | 'awaitingVerification'
  | 'current'
  | 'superseded'
  | 'unqualified';

/** Stage07 B2b2: the structured outcome of one backup run. Exactly the
 *  Rust `BackupJobResultDto` wire form — a boolean never represented
 *  "verified", so it is gone. */
export interface BackupJobResult {
  outcome: 'verified' | 'awaitingVerification' | 'failed' | 'skipped';
  statusWriteFailed: boolean;
}

/** Mirrors BackupStatus in src-tauri/src/commands/backup.rs (camelCase). */
export interface BackupStatus {
  everRan: boolean;
  lastRunAt: string | null;
  snapshotId: string | null;
  drillPassed: boolean;
  stale: boolean;
  failure: string | null;
  pushedTo: string | null;
  wrappingKeyPresent: boolean;
  scheduleInstalled: boolean;
  toolCopyOk: boolean;
  scheduleSupported: boolean;
  destinationKind: 'agent' | 'folder' | 'local-only';
  destinationPresent: boolean;
  destinationMissing: boolean;
  /** Stage03 B1b1: coverage qualification of the last run — 'DEVICE' /
   *  'LIBRARY' (qualified), 'DB_ONLY_LIMITED', 'LEGACY_UNQUALIFIED',
   *  'UNQUALIFIED(<scope>)', or null when the run predates v4. */
  coverageQualification: string | null;
  /** Stage04 B1b2: LIVE retention qualification of the current
   *  destination root (authenticated anchor state + exact stored
   *  envelope). Absent/false ⇒ never a protected badge. */
  retentionQualified: boolean;
  /** Stage04 B1b2: bounded, path-redacted last-attempt failure text. */
  lastAttemptAt: string | null;
  lastAttemptFailure: string | null;
  verifiedRecoveryPoint: VerifiedRecoveryPoint | null;
  retentionReason: string | null;
  /** Stage07 B2b2 — all four Stage07 fields; legacy/absent stays
   *  null/unqualified, never synthesized healthy. */
  lastAttemptOutcome: BackupJobResult['outcome'] | null;
  remoteVerificationState: RemoteVerificationState;
  remoteCandidateState: RemoteCandidateState | null;
  sourceQualificationConfigured: boolean;
  /** True when a non-empty append token is stored in the encrypted DB.
   *  The plaintext token itself is scrubbed from `get_settings` and never
   *  sent to the webview JS heap. */
  hasAppendToken: boolean;
  /** Configured folder destination path (non-secret display metadata). */
  destPath: string | null;
  /** Short human label for the configured backup folder/volume. */
  destDisplayName: string | null;
  /** Configured backup server URL scrubbed of credentials/query/fragment. */
  targetUrl: string | null;
  /** Installed macOS daily schedule hour (0..23), if any. */
  scheduleHour: number | null;
  /** Installed macOS daily schedule minute (0..59), if any. */
  scheduleMinute: number | null;
  /** Bounded failure classifier code for plain-English remediation. */
  failureCode: string | null;
  /** Opaque keyed recovery-domain ID (`retention::recovery_domain`, non-secret). */
  recoveryDomain: string | null;
}

export interface DestinationProbe {
  writable: boolean;
  freeBytes: number | null;
  problem: string | null;
  isInsideAppData: boolean;
  isRemovableVolume: boolean | null;
  estimatedBackupBytes: number | null;
}

export interface SameVolumeCheck {
  sameVolume: boolean | null;
  overlapsPath: boolean;
}

export interface AgentProbe {
  ok: boolean;
  problem: string | null;
  /** Stage07 B2b2: true when the probed target presented QUALIFIED_V1
   *  capabilities matching the (optional) trust export. */
  qualified?: boolean | null;
}

export interface EscrowArtifacts {
  sheetPath: string;
  usbPath: string;
  recoveryDomain: string;
}

export function getBackupStatus(): Promise<BackupStatus> {
  return invoke('backup_status');
}

export function refreshBackupToolCopy(): Promise<string> {
  return invoke('backup_refresh_tool_copy');
}

export function checkBackupSameVolume(pathA: string, pathB: string): Promise<SameVolumeCheck> {
  return invoke('backup_check_same_volume', { pathA, pathB });
}

export function escrowInit(outDir: string): Promise<EscrowArtifacts> {
  return invoke('backup_escrow_init', { outDir });
}

export function escrowVerify(file: string): Promise<string> {
  return invoke('backup_escrow_verify', { file });
}

export function installBackupSchedule(
  hour: number,
  minute: number,
  url: string | null,
  token: string | null,
  destPath: string | null,
): Promise<string> {
  return invoke('backup_install_schedule', { hour, minute, url, token, destPath });
}

export async function backupConfigureFolder(destPath: string): Promise<AppConfig> {
  return invoke<AppConfig>('backup_configure_folder', { destPath });
}

export function testBackupDestination(destPath: string): Promise<DestinationProbe> {
  return invoke('backup_test_destination', { destPath });
}

export function testBackupAgent(
  url: string,
  token: string,
  qualificationJson?: string | null,
): Promise<AgentProbe> {
  return invoke('backup_test_agent', {
    url,
    token,
    qualificationJson: qualificationJson ?? null,
  });
}

/** Stage07 B2b2 result of saving the agent target configuration. */
export interface ConfigureAgentResult {
  configured: boolean;
  targetId: string;
  scope: string;
}

/** Stage07 B2b2: persist destination + imported trust expectations in
 *  ONE backend transaction — deliberately independent of installing a
 *  schedule. A blank token means "keep the stored one" (same target
 *  only; the backend refuses a URL switch without a fresh token and
 *  export). The token itself is never returned. */
export function configureBackupAgent(
  url: string,
  token: string | null,
  qualificationJson: string | null,
): Promise<ConfigureAgentResult> {
  return invoke('backup_configure_agent', {
    url,
    token,
    qualificationJson,
  });
}

/** Stage07 B2b2: the ONE freshness predicate shared by every consumer
 *  (component, wizard, tests). Fresh means a BOUNDED nonnegative age:
 *  `0 <= age < 48h`. A future timestamp (even 1ms), an invalid/absent
 *  one, exactly-48h and stale are all NOT fresh — the old one-sided
 *  `Date.now() - t < 48h` check that green-lit future clocks is gone. */
export const FRESH_WINDOW_MS = 48 * 3_600_000;

export function verificationAgeMs(verifiedAt: string, now: number = Date.now()): number | null {
  const t = Date.parse(verifiedAt);
  if (!Number.isFinite(t)) return null; // missing/invalid = unknown
  return now - t; // negative = future (clock skew/rollback)
}

export function isFreshVerification(verifiedAt: string, now: number = Date.now()): boolean {
  const age = verificationAgeMs(verifiedAt, now);
  return age !== null && age >= 0 && age < FRESH_WINDOW_MS;
}

/** Honest human wording for a timestamp (Stage07 B2b2, replaces the
 *  pane's local fmtWhen): future → clock/time unknown, invalid/absent
 *  → unknown time — NEVER "just now" for a future value or "Invalid
 *  Date" for an unparseable one. */
export function describeWhen(iso: string | null, now: number = Date.now()): string {
  if (!iso) return 'never';
  const t = Date.parse(iso);
  if (!Number.isFinite(t)) return 'unknown time';
  const ageMs = now - t;
  if (ageMs < 0) return 'clock/time unknown';
  const h = Math.floor(ageMs / 3_600_000);
  if (h < 1) return 'less than an hour ago';
  if (h < 48) return `${h}h ago`;
  return new Date(t).toLocaleDateString();
}

/** True when a VERIFIED recovery point genuinely protects the data:
 *  the recovery key exists, an off-machine-capable destination is
 *  configured AND currently certifiable (an attached folder, or a
 *  correctly bound CURRENT agent anchor per the live readback), the
 *  backend certified the current root's authenticated anchor state
 *  (retentionQualified + a verified point), and the verification is
 *  fresh (`0 <= age < 48h`, shared helper). A raw drillPassed boolean,
 *  a legacy/DB_ONLY run, local-only setups, an unreachable/unqualified
 *  remote and any future/invalid timestamp can never promote.
 *  (Stage04 B1b2; agent branch + shared freshness: Stage07 B2b2.) */
export function isProtected(s: BackupStatus, now: number = Date.now()): boolean {
  if (!s.wrappingKeyPresent) return false;
  if (s.destinationKind === 'folder') {
    if (s.destinationMissing) return false;
    if (!s.destinationPresent) return false;
  } else if (s.destinationKind === 'agent') {
    // Only a correctly bound LIVE current anchor protects; an
    // unreachable or unqualified readback is honestly not protected.
    if (s.remoteVerificationState !== 'current') return false;
  } else {
    return false; // local-only = this device only
  }
  if (s.retentionQualified !== true) return false;
  const vp = s.verifiedRecoveryPoint;
  if (!vp || vp.retentionQualified !== true) return false;
  return isFreshVerification(vp.verifiedAt, now);
}

export type BackupHealthCode =
  | 'protected'
  | 'drive-unplugged'
  | 'drive-reconnected'
  | 'server-unreachable'
  | 'server-unqualified'
  | 'server-unconfigured'
  | 'awaiting-verification'
  | 'failed'
  | 'stale'
  | 'clock-skew'
  | 'time-unknown'
  | 'not-verified'
  | 'local-only'
  | 'never-ran';

export interface BackupHealthSummary {
  code: BackupHealthCode;
  /** Visual severity: `'good'` is strictly reserved for fresh, verified
   *  off-device protection (`isProtected`). Local-only and awaiting-verification
   *  are never `'good'`. */
  severity: 'good' | 'warn' | 'info' | 'bad';
  /** Short pill/banner headline (2-4 words). */
  shortLabel: string;
  /** One-sentence clinician-friendly status line. */
  summary: string;
  /** True when the global StatusBar/BackupHealthBanner should alert a user who
   *  has configured backups. */
  needsAttention: boolean;
}

/**
 * Shared pure health classifier consumed by `StatusBar`, `BackupHealthBanner`,
 * and `Backup.svelte`. Uses LIVE destination facts (`destinationPresent`,
 * `remoteVerificationState`) and bounded verified-point freshness
 * (`0 <= age < 48h` via `verificationAgeMs`/`isFreshVerification`, never
 * backend `status.stale`).
 */
export function classifyBackupHealth(
  s: BackupStatus,
  now: number = Date.now(),
): BackupHealthSummary {
  const destName = s.destDisplayName ? `“${s.destDisplayName}”` : 'your backup folder';
  const vp = s.verifiedRecoveryPoint;
  const qualifiedVp = vp && vp.retentionQualified === true ? vp : null;
  const age = qualifiedVp ? verificationAgeMs(qualifiedVp.verifiedAt, now) : null;
  const fresh = qualifiedVp !== null && isFreshVerification(qualifiedVp.verifiedAt, now);

  // 1. Live folder attachment beats stale attempt flags:
  //    - If the drive is currently unplugged (`!destinationPresent`), alert
  //      immediately even when `destinationMissing === false` (unplugged after
  //      a successful run before the next scheduled attempt).
  //    - If the last attempt saw it missing but it is now plugged back in
  //      (`destinationMissing && destinationPresent`), prompt to run now.
  if (s.destinationKind === 'folder') {
    if (!s.destinationPresent) {
      const last = qualifiedVp
        ? `Last verified ${describeWhen(qualifiedVp.verifiedAt, now)}.`
        : s.lastRunAt
          ? `Last backup ${describeWhen(s.lastRunAt, now)}.`
          : 'Connect the drive to back up.';
      return {
        code: 'drive-unplugged',
        severity: 'warn',
        shortLabel: 'Backup drive unplugged',
        summary: `Connect ${destName} to keep your backups up to date. ${last}`,
        needsAttention: true,
      };
    }
    if (s.destinationMissing && s.destinationPresent) {
      return {
        code: 'drive-reconnected',
        severity: 'warn',
        shortLabel: 'Backup drive reconnected',
        summary: `${destName} is connected again — click Back up now to update your backup.`,
        needsAttention: true,
      };
    }
  }

  // 2. Live remote Backup Server readback states (Stage07/Stage09).
  if (s.destinationKind === 'agent') {
    if (s.remoteVerificationState === 'unavailable') {
      return {
        code: 'server-unreachable',
        severity: 'warn',
        shortLabel: 'Backup server unreachable',
        summary:
          'FerriScribe could not verify your backup server right now. Check your network or VPN connection.',
        needsAttention: true,
      };
    }
    if (s.remoteVerificationState === 'unqualified') {
      return {
        code: 'server-unqualified',
        severity: 'bad',
        shortLabel: 'Backup server mismatch',
        summary:
          'The backup server did not match your clinic trust export. Review Backup Settings before relying on it.',
        needsAttention: true,
      };
    }
    if (s.remoteVerificationState === 'unconfigured') {
      return {
        code: 'server-unconfigured',
        severity: 'warn',
        shortLabel: 'Backup setup incomplete',
        summary:
          'Finish connecting your backup server and recovery key in Backup Settings.',
        needsAttention: true,
      };
    }
  }

  // 3. No local attempt AND no live verified anchor → Never ran.
  if (!s.everRan && !qualifiedVp) {
    if (
      s.destinationKind === 'agent' &&
      s.remoteVerificationState === 'noAnchor' &&
      s.remoteCandidateState === 'awaitingVerification'
    ) {
      return {
        code: 'awaiting-verification',
        severity: 'info',
        shortLabel: 'Awaiting server check',
        summary: 'Your backup was uploaded and is waiting for server confirmation.',
        needsAttention: false,
      };
    }
    return {
      code: 'never-ran',
      severity: 'bad',
      shortLabel: 'No backup yet',
      summary:
        s.destinationKind === 'folder'
          ? `Ready for your first backup to ${destName}.`
          : 'Run your first backup to create a verified recovery point.',
      needsAttention: s.destinationKind !== 'local-only' || s.wrappingKeyPresent,
    };
  }

  // 4. Last attempt failed (while honestly noting any retained verified point).
  if (s.everRan && (s.failure || (!s.drillPassed && s.lastAttemptOutcome === 'failed'))) {
    const retained = qualifiedVp
      ? ` Your previous backup from ${describeWhen(qualifiedVp.verifiedAt, now)} is still safe.`
      : '';
    return {
      code: 'failed',
      severity: qualifiedVp ? 'warn' : 'bad',
      shortLabel: 'Last backup failed',
      summary: `The most recent backup attempt did not finish.${retained}`,
      needsAttention: true,
    };
  }

  // 5. Remote server uploaded a candidate awaiting server-side verification
  //    when no current anchor exists yet.
  if (
    s.destinationKind === 'agent' &&
    !qualifiedVp &&
    (s.lastAttemptOutcome === 'awaitingVerification' ||
      s.remoteCandidateState === 'awaitingVerification')
  ) {
    return {
      code: 'awaiting-verification',
      severity: 'info',
      shortLabel: 'Waiting for server check',
      summary:
        'Your latest backup was uploaded and is waiting for confirmation from the backup server.',
      needsAttention: false,
    };
  }

  // 6. No qualified verified recovery point despite a run.
  if (!qualifiedVp) {
    return {
      code: 'not-verified',
      severity: 'warn',
      shortLabel: 'Backup not verified',
      summary: 'Your last backup has not passed a recovery check yet — run Back up now to verify.',
      needsAttention: true,
    };
  }

  // 7. Timestamp honesty checks on the verified recovery point (Stage07).
  if (age === null) {
    return {
      code: 'time-unknown',
      severity: 'warn',
      shortLabel: 'Backup time unknown',
      summary: 'FerriScribe could not read the last backup timestamp — run Back up now to refresh.',
      needsAttention: true,
    };
  }
  if (age < 0) {
    return {
      code: 'clock-skew',
      severity: 'warn',
      shortLabel: 'Clock mismatch',
      summary: `Last backup timestamp is in the future (${describeWhen(qualifiedVp.verifiedAt, now)}). Check your system clock.`,
      needsAttention: true,
    };
  }
  if (!fresh) {
    return {
      code: 'stale',
      severity: 'warn',
      shortLabel: 'Backup overdue',
      summary: `Last verified backup was ${describeWhen(qualifiedVp.verifiedAt, now)}. Run Back up now to protect recent notes.`,
      needsAttention: true,
    };
  }

  // 8. Fresh verified recovery point: distinguish genuine off-device protection
  //    (folder/agent, with wrapping key) from local-only (amber, never green).
  if (s.destinationKind === 'local-only') {
    return {
      code: 'local-only',
      severity: 'warn',
      shortLabel: 'On this computer only',
      summary: `Last backup ${describeWhen(qualifiedVp.verifiedAt, now)} is stored only on this computer. Add a USB drive or server to protect against hardware loss.`,
      needsAttention: true,
    };
  }

  if (!s.wrappingKeyPresent) {
    return {
      code: 'not-verified',
      severity: 'warn',
      shortLabel: 'Recovery key missing',
      summary: 'Generate and print your recovery key in Backup Settings to protect your backups.',
      needsAttention: true,
    };
  }

  const when = describeWhen(qualifiedVp.verifiedAt, now);
  return {
    code: 'protected',
    severity: 'good',
    shortLabel: 'Protected',
    summary:
      s.destinationKind === 'agent'
        ? `Protected on backup server · last verified ${when}.`
        : `Protected on ${destName} · last verified ${when}.`,
    needsAttention: false,
  };
}

/** Parse an <input type="time"> value ("HH:MM") into [hour, minute], or
 *  null when invalid. */
export function parseTimeOfDay(v: string): [number, number] | null {
  const m = /^(\d{1,2}):(\d{2})$/.exec(v.trim());
  if (!m) return null;
  const h = Number(m[1]);
  const min = Number(m[2]);
  if (h > 23 || min > 59) return null;
  return [h, min];
}

export function uninstallBackupSchedule(): Promise<string> {
  return invoke('backup_uninstall_schedule');
}

/** Runs the full backup job; resolves with the STRUCTURED outcome
 * (Stage07 B2b2) — `verified` means restore-drill-verified,
 * `awaitingVerification` means a QUEUED upload (CLI exit 0 means the
 * same), never a boolean. Progress arrives via `backup-job` events
 * (subscribe with onBackupJobEvent). */
export function runBackupNow(): Promise<BackupJobResult> {
  return invoke('backup_run_now');
}

export interface BackupJobEvent {
  kind: 'step' | 'ok' | 'fail';
  line: string;
  phase?: 'preparing' | 'copying' | 'verifying' | 'skipped';
}

export async function onBackupJobEvent(cb: (e: BackupJobEvent) => void): Promise<UnlistenFn> {
  return listen<BackupJobEvent>('backup-job', (event) => cb(event.payload));
}

export interface VerifyRecoveryKeyResult {
  matches: boolean;
  message: string;
}

export function verifyRecoveryKey(params: {
  filePath?: string | null;
  keyHex?: string | null;
  checkCode?: string | null;
}): Promise<VerifyRecoveryKeyResult> {
  return invoke('backup_verify_recovery_key', {
    filePath: params.filePath ?? null,
    keyHex: params.keyHex ?? null,
    checkCode: params.checkCode ?? null,
  });
}

export interface RestoreDrillResult {
  passed: boolean;
  snapshotId: string;
  createdAt: string | null;
  notesChecked: number;
  audioFilesChecked: number;
  qualification: string;
  failures: string[];
}

export function runRestoreDrill(): Promise<RestoreDrillResult> {
  return invoke('backup_run_restore_drill');
}

export function getEscrowPrintContent(): Promise<string> {
  return invoke('backup_escrow_print_content');
}

export function deleteEscrowArtifact(path: string): Promise<void> {
  return invoke('backup_delete_escrow_artifact', { path });
}
