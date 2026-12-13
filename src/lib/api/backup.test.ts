import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  classifyBackupHealth,
  configureBackupAgent,
  describeWhen,
  isFreshVerification,
  isProtected,
  parseTimeOfDay,
  runBackupNow,
  testBackupAgent,
  verificationAgeMs,
  FRESH_WINDOW_MS,
  type BackupStatus,
  type VerifiedRecoveryPoint,
} from './backup';

// Only the native IO boundary is mocked; the real wrapper logic runs.
const mockInvoke = vi.fn();
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...a: unknown[]) => mockInvoke(...(a as [])),
}));

function verifiedPoint(over: Partial<VerifiedRecoveryPoint> = {}): VerifiedRecoveryPoint {
  return {
    snapshotId: 'snap-x',
    verifiedAt: new Date().toISOString(),
    scope: 'DEVICE',
    coverage: {
      scope: 'DEVICE', required: 2, captured: 2, excludedRemote: 0, pending: 0,
      missingRequired: 0, unknown: 0, audioFree: 0, pendingReservations: 0, recordingCount: 2,
    },
    envelopeSha256: 'a'.repeat(64),
    anchorGeneration: 2,
    destinationKind: 'folder',
    rootId: 'root-x',
    retentionQualified: true,
    commitSequence: 4,
    evidenceSha256: null,
    ...over,
  };
}

function status(over: Partial<BackupStatus>): BackupStatus {
  return {
    everRan: true,
    lastRunAt: new Date().toISOString(),
    snapshotId: 'snap-x',
    drillPassed: true,
    stale: false,
    failure: null,
    pushedTo: '/Volumes/BK',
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
    verifiedRecoveryPoint: verifiedPoint(),
    retentionReason: null,
    lastAttemptOutcome: 'verified',
    remoteVerificationState: 'notApplicable',
    remoteCandidateState: null,
    sourceQualificationConfigured: false,
    hasAppendToken: false,
    destPath: '/Volumes/BK',
    destDisplayName: 'BK',
    targetUrl: null,
    scheduleHour: 2,
    scheduleMinute: 0,
    failureCode: null,
    recoveryDomain: null,
    ...over,
  };
}

describe('isProtected', () => {
  it('is true for a configured, drilled, fresh backup', () => {
    expect(isProtected(status({}))).toBe(true);
  });
  it('local-only is never protected even when drills pass', () => {
    expect(isProtected(status({ destinationKind: 'local-only' }))).toBe(false);
  });
  it('missing escrow key is not protected', () => {
    expect(isProtected(status({ wrappingKeyPresent: false }))).toBe(false);
  });
  it('a failed drill with NO verified point is not protected (the retained-point case has its own test)', () => {
    expect(
      isProtected(status({ drillPassed: false, verifiedRecoveryPoint: null, retentionQualified: false })),
    ).toBe(false);
  });
  it('a raw drill pass without v4 coverage qualification is not protected (G9)', () => {
    expect(isProtected(status({ coverageQualification: null, retentionQualified: false, verifiedRecoveryPoint: null }))).toBe(false);
    expect(isProtected(status({ coverageQualification: 'LEGACY_UNQUALIFIED', retentionQualified: false, verifiedRecoveryPoint: null }))).toBe(false);
    expect(isProtected(status({ coverageQualification: 'DB_ONLY_LIMITED', retentionQualified: false, verifiedRecoveryPoint: null }))).toBe(false);
    expect(isProtected(status({ coverageQualification: 'UNQUALIFIED(DEVICE)', retentionQualified: false, verifiedRecoveryPoint: null }))).toBe(false);
  });
  it('coverage scope alone cannot promote: live retention qualification is also required (G9, Stage04 B1b2)', () => {
    expect(isProtected(status({ retentionQualified: false }))).toBe(false);
    expect(isProtected(status({ retentionQualified: undefined as unknown as boolean }))).toBe(false);
    // The backend's live verified point must agree, not just a flag.
    expect(
      isProtected(
        status({
          verifiedRecoveryPoint: verifiedPoint({ retentionQualified: false }),
        }),
      ),
    ).toBe(false);
  });
  it('a stale run without a verified point is not protected', () => {
    expect(
      isProtected(status({ stale: true, verifiedRecoveryPoint: null, retentionQualified: false })),
    ).toBe(false);
  });
  it('a stale VERIFIED time is not protected even when the attempt is fresh (Stage04)', () => {
    expect(
      isProtected(
        status({
          verifiedRecoveryPoint: verifiedPoint({
            verifiedAt: new Date(Date.now() - 96 * 3_600_000).toISOString(),
          }),
        }),
      ),
    ).toBe(false);
  });
  it('a missing/invalid verified timestamp is unknown, not fresh', () => {
    expect(isProtected(status({ verifiedRecoveryPoint: verifiedPoint({ verifiedAt: 'garbage' }) }))).toBe(false);
  });
  it('agent is never protected by local state alone (Stage07: live current required)', () => {
    expect(isProtected(status({ destinationKind: 'agent' }))).toBe(false);
    expect(
      isProtected(status({ destinationKind: 'agent', remoteVerificationState: 'unconfigured' })),
    ).toBe(false);
    expect(
      isProtected(status({ destinationKind: 'agent', remoteVerificationState: 'unavailable' })),
    ).toBe(false);
    expect(
      isProtected(status({ destinationKind: 'agent', remoteVerificationState: 'unqualified' })),
    ).toBe(false);
  });
  it('Stage09 P2: noAnchor is never protected — fail closed even with a point-shaped payload', () => {
    // The additive wire state fails closed: no verified point can exist
    // alongside it on the real wire, and the predicate does not infer
    // protection from anything but a live `current` read.
    expect(
      isProtected(
        status({
          everRan: false,
          destinationKind: 'agent',
          remoteVerificationState: 'noAnchor',
          remoteCandidateState: 'awaitingVerification',
          lastAttemptOutcome: 'awaitingVerification',
          retentionQualified: false,
          verifiedRecoveryPoint: null,
        }),
      ),
    ).toBe(false);
    // Even a contradictory payload (stale point copy) cannot promote:
    // the state gate runs before the point check.
    expect(
      isProtected(
        status({
          destinationKind: 'agent',
          remoteVerificationState: 'noAnchor',
          verifiedRecoveryPoint: verifiedPoint({ destinationKind: 'agent' }),
        }),
      ),
    ).toBe(false);
  });
  it('a correctly bound CURRENT agent anchor with a fresh verified point protects (Stage07)', () => {
    expect(
      isProtected(
        status({
          destinationKind: 'agent',
          remoteVerificationState: 'current',
          verifiedRecoveryPoint: verifiedPoint({ destinationKind: 'agent' }),
        }),
      ),
    ).toBe(true);
    // But a future verifiedAt on the agent anchor is NOT protected.
    expect(
      isProtected(
        status({
          destinationKind: 'agent',
          remoteVerificationState: 'current',
          verifiedRecoveryPoint: verifiedPoint({
            destinationKind: 'agent',
            verifiedAt: new Date(Date.now() + 24 * 3_600_000).toISOString(),
          }),
        }),
      ),
    ).toBe(false);
  });
  it('a detached folder is not protected (destinationPresent gate)', () => {
    expect(isProtected(status({ destinationPresent: false }))).toBe(false);
  });
  it('accepts unqualified remoteCandidateState and hasAppendToken on BackupStatus', () => {
    const s = status({
      destinationKind: 'agent',
      remoteVerificationState: 'current',
      remoteCandidateState: 'unqualified',
      hasAppendToken: true,
      verifiedRecoveryPoint: verifiedPoint({ destinationKind: 'agent' }),
    });
    expect(s.remoteCandidateState).toBe('unqualified');
    expect(s.hasAppendToken).toBe(true);
    expect(isProtected(s)).toBe(true);
  });
});

describe('isFreshVerification / verificationAgeMs — fixed-clock matrix (K6, finding 1)', () => {
  // A fixed "now" so the matrix is deterministic.
  const NOW = Date.parse('2026-11-05T12:00:00Z');
  const at = (offsetMs: number) => new Date(NOW + offsetMs).toISOString();

  it('fresh: age 0, 1ms, 47h59m', () => {
    expect(isFreshVerification(at(0), NOW)).toBe(true);
    expect(isFreshVerification(at(-1), NOW)).toBe(true);
    expect(isFreshVerification(at(-(FRESH_WINDOW_MS - 60_000)), NOW)).toBe(true);
  });
  it('NOT fresh: exactly 48h, 48h+1ms, 96h stale', () => {
    expect(isFreshVerification(at(-FRESH_WINDOW_MS), NOW)).toBe(false);
    expect(isFreshVerification(at(-(FRESH_WINDOW_MS + 1)), NOW)).toBe(false);
    expect(isFreshVerification(at(-96 * 3_600_000), NOW)).toBe(false);
  });
  it('NOT fresh: future by 1ms, 24h (the old one-sided check green-lit these)', () => {
    expect(isFreshVerification(at(1), NOW)).toBe(false);
    expect(isFreshVerification(at(24 * 3_600_000), NOW)).toBe(false);
  });
  it('NOT fresh: invalid/absent timestamps', () => {
    expect(isFreshVerification('not-a-time', NOW)).toBe(false);
    expect(verificationAgeMs('not-a-time', NOW)).toBeNull();
  });
  it('age is a bounded nonnegative interval when fresh', () => {
    expect(verificationAgeMs(at(-3_600_000), NOW)).toBe(3_600_000);
    expect(verificationAgeMs(at(3_600_000), NOW)).toBe(-3_600_000); // future = negative
  });
});

describe('describeWhen — honest wording (K6, findings 1+3)', () => {
  const NOW = Date.parse('2026-11-05T12:00:00Z');
  it('never says "just now" for a future timestamp', () => {
    expect(describeWhen(new Date(NOW + 24 * 3_600_000).toISOString(), NOW)).toBe('clock/time unknown');
    expect(describeWhen(new Date(NOW + 1).toISOString(), NOW)).toBe('clock/time unknown');
  });
  it('never renders "Invalid Date" for unparseable input', () => {
    expect(describeWhen('garbage', NOW)).toBe('unknown time');
    expect(describeWhen(null, NOW)).toBe('never');
  });
  it('honest recent/stale wording', () => {
    expect(describeWhen(new Date(NOW - 30 * 60_000).toISOString(), NOW)).toBe('less than an hour ago');
    expect(describeWhen(new Date(NOW - 5 * 3_600_000).toISOString(), NOW)).toBe('5h ago');
    expect(describeWhen(new Date(NOW - 96 * 3_600_000).toISOString(), NOW)).not.toContain('ago');
  });
});

describe('IPC wrappers forward the exact Rust contract (K5)', () => {
  afterEach(() => mockInvoke.mockReset());

  it('runBackupNow returns the structured outcome — never a boolean', async () => {
    mockInvoke.mockResolvedValue({ outcome: 'awaitingVerification', statusWriteFailed: false });
    const r = await runBackupNow();
    expect(r).toEqual({ outcome: 'awaitingVerification', statusWriteFailed: false });
    expect(mockInvoke).toHaveBeenCalledWith('backup_run_now');
  });

  it('testBackupAgent forwards the optional qualification JSON as null', async () => {
    mockInvoke.mockResolvedValue({ ok: true, problem: null, qualified: true });
    await testBackupAgent('https://t.example/', 'tok');
    expect(mockInvoke).toHaveBeenCalledWith('backup_test_agent', {
      url: 'https://t.example/',
      token: 'tok',
      qualificationJson: null,
    });
    await testBackupAgent('https://t.example/', 'tok', '{"version":1}');
    expect(mockInvoke).toHaveBeenLastCalledWith('backup_test_agent', {
      url: 'https://t.example/',
      token: 'tok',
      qualificationJson: '{"version":1}',
    });
  });

  it('configureBackupAgent maps camelCase args and returns the camelCase DTO', async () => {
    mockInvoke.mockResolvedValue({ configured: true, targetId: '0f0e0d0c-…', scope: 'DEVICE' });
    const r = await configureBackupAgent('https://t.example/', null, '{"version":1}');
    expect(mockInvoke).toHaveBeenCalledWith('backup_configure_agent', {
      url: 'https://t.example/',
      token: null,
      qualificationJson: '{"version":1}',
    });
    expect(r.configured).toBe(true);
    expect(r.scope).toBe('DEVICE');
  });
});

describe('parseTimeOfDay', () => {
  it('parses HH:MM', () => {
    expect(parseTimeOfDay('03:30')).toEqual([3, 30]);
    expect(parseTimeOfDay('23:59')).toEqual([23, 59]);
  });
  it('rejects out-of-range and garbage', () => {
    expect(parseTimeOfDay('24:00')).toBeNull();
    expect(parseTimeOfDay('03:60')).toBeNull();
    expect(parseTimeOfDay('around 3')).toBeNull();
    expect(parseTimeOfDay('')).toBeNull();
  });
});

describe('classifyBackupHealth', () => {
  const now = Date.parse('2026-12-13T12:00:00Z');

  it('flags drive unplugged immediately before any failed attempt (destinationPresent=false, destinationMissing=false)', () => {
    const h = classifyBackupHealth(
      status({
        destinationKind: 'folder',
        destinationPresent: false,
        destinationMissing: false,
        destDisplayName: 'ClinicUSB',
      }),
      now,
    );
    expect(h.code).toBe('drive-unplugged');
    expect(h.severity).toBe('warn');
    expect(h.needsAttention).toBe(true);
    expect(h.summary).toContain('ClinicUSB');
  });

  it('flags drive reconnected when destinationMissing is true and destinationPresent is true', () => {
    const h = classifyBackupHealth(
      status({
        destinationKind: 'folder',
        destinationPresent: true,
        destinationMissing: true,
        destDisplayName: 'ClinicUSB',
      }),
      now,
    );
    expect(h.code).toBe('drive-reconnected');
    expect(h.needsAttention).toBe(true);
  });

  it('handles remote server unavailable and unqualified readback', () => {
    const unavail = classifyBackupHealth(
      status({ destinationKind: 'agent', remoteVerificationState: 'unavailable' }),
      now,
    );
    expect(unavail.code).toBe('server-unreachable');
    expect(unavail.needsAttention).toBe(true);

    const unqual = classifyBackupHealth(
      status({ destinationKind: 'agent', remoteVerificationState: 'unqualified' }),
      now,
    );
    expect(unqual.code).toBe('server-unqualified');
    expect(unqual.severity).toBe('bad');
    expect(unqual.needsAttention).toBe(true);
  });

  it('flags future timestamp, invalid timestamp, and exact 48h boundary honestly', () => {
    const future = classifyBackupHealth(
      status({
        verifiedRecoveryPoint: verifiedPoint({
          verifiedAt: new Date(now + 60_000).toISOString(),
        }),
      }),
      now,
    );
    expect(future.code).toBe('clock-skew');
    expect(future.severity).toBe('warn');

    const invalid = classifyBackupHealth(
      status({
        verifiedRecoveryPoint: verifiedPoint({ verifiedAt: 'not-a-date' }),
      }),
      now,
    );
    expect(invalid.code).toBe('time-unknown');
    expect(invalid.severity).toBe('warn');

    const exact48h = classifyBackupHealth(
      status({
        verifiedRecoveryPoint: verifiedPoint({
          verifiedAt: new Date(now - FRESH_WINDOW_MS).toISOString(),
        }),
      }),
      now,
    );
    expect(exact48h.code).toBe('stale');
    expect(exact48h.needsAttention).toBe(true);
  });

  it('recognizes a fresh live verified anchor even when everRan is false (Stage09)', () => {
    const h = classifyBackupHealth(
      status({
        everRan: false,
        lastRunAt: null,
        destinationKind: 'agent',
        remoteVerificationState: 'current',
        verifiedRecoveryPoint: verifiedPoint({
          destinationKind: 'agent',
          verifiedAt: new Date(now - 3_600_000).toISOString(),
        }),
      }),
      now,
    );
    expect(h.code).toBe('protected');
    expect(h.severity).toBe('good');
    expect(h.needsAttention).toBe(false);
  });

  it('never styles local-only as good/green', () => {
    const h = classifyBackupHealth(
      status({
        destinationKind: 'local-only',
        verifiedRecoveryPoint: verifiedPoint({
          destinationKind: 'local',
          verifiedAt: new Date(now - 60_000).toISOString(),
        }),
      }),
      now,
    );
    expect(h.code).toBe('local-only');
    expect(h.severity).toBe('warn');
  });
});
