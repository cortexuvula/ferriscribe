// @vitest-environment jsdom
// Stage07 B2b2 (K5/K6): the REAL BackupWizard component — the manual
// nonsecret trust-export import, "Save target configuration" WITHOUT
// any schedule install, and the structured first-run outcome (queued vs
// verified vs failed vs skipped). Only native IO boundaries are mocked.
import { cleanup, render, screen, fireEvent, waitFor } from '@testing-library/svelte';
import { afterEach, describe, expect, it, vi } from 'vitest';

const mockInvoke = vi.fn();
const mockListen = vi.fn(async () => () => {});
const mockOpen = vi.fn<() => Promise<string | null>>(async () => null);

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...a: unknown[]) => mockInvoke(...(a as [])),
}));
vi.mock('@tauri-apps/api/event', () => ({
  listen: (...a: unknown[]) => mockListen(...(a as [])),
}));
vi.mock('@tauri-apps/plugin-dialog', () => ({
  open: (...a: unknown[]) => mockOpen(...(a as [])),
}));
vi.mock('@tauri-apps/plugin-opener', () => ({
  revealItemInDir: vi.fn(),
}));
const mockSettingsLoad = vi.fn(async () => true);
const mockApplyCommitted = vi.fn();

vi.mock('../../stores/settings.svelte', () => ({
  settings: {
    loaded: true,
    load: () => mockSettingsLoad(),
    applyCommitted: (cfg: unknown) => mockApplyCommitted(cfg),
    state: {
      backup_target_url: null,
      backup_append_token: null,
    },
  },
}));

import BackupWizard from './BackupWizard.svelte';
import { backupStatusStore } from '../../stores/backupStatus.svelte';

const TRUST_EXPORT = JSON.stringify({
  version: 1,
  target_url: 'https://backup.example.com/',
  target_id: '0f0e0d0c-0b0a-4901-8201-030405060708',
  recovery_domain: 'a1b2c3d4e5f6a7b8a1b2c3d4e5f6a7b8a1b2c3d4e5f6a7b8a1b2c3d4e5f6a7b8',
  key_epoch: 1,
  verifier_epoch: 1,
  scope: 'DEVICE',
  trust_root_pem: null,
});

function statusPayload(over: Record<string, unknown> = {}) {
  return {
    everRan: false,
    lastRunAt: null,
    snapshotId: null,
    drillPassed: false,
    stale: true,
    failure: null,
    pushedTo: null,
    wrappingKeyPresent: true,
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
    ...over,
  };
}

afterEach(() => {
  cleanup();
  backupStatusStore.reset();
  mockInvoke.mockReset();
  mockOpen.mockReset();
  mockSettingsLoad.mockClear();
  mockApplyCommitted.mockClear();
});

describe('BackupWizard (Stage07 B2b2)', () => {
  it('agent destination offers the trust-export textarea and a Save that works WITHOUT a schedule', async () => {
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') return Promise.resolve(statusPayload());
      if (cmd === 'backup_configure_agent')
        return Promise.resolve({
          configured: true,
          targetId: '0f0e0d0c-0b0a-4901-8201-030405060708',
          scope: 'DEVICE',
        });
      return Promise.resolve({});
    });
    render(BackupWizard);
    await waitFor(() => screen.getByText(/Backup server/));

    // Choose the agent card and fill URL/token/trust export.
    await fireEvent.click(screen.getByText(/Backup server/));
    const url = screen.getByLabelText('Target URL');
    const token = screen.getByLabelText('Append token');
    const trust = screen.getByLabelText(/Admin trust export/);
    await fireEvent.input(url, { target: { value: 'https://backup.example.com/' } });
    await fireEvent.input(token, { target: { value: 'append-tok' } });
    await fireEvent.input(trust, { target: { value: TRUST_EXPORT } });

    // Save is enabled only once URL + export are present.
    const save = screen.getByTestId('save-target-config');
    expect(save).not.toHaveProperty('disabled', true);

    await fireEvent.click(save);
    await waitFor(() => screen.getByTestId('saved-config'));
    expect(screen.getByTestId('saved-config').textContent).toContain('no schedule was installed');
    // The ONLY backend command persisted the config — no schedule call.
    expect(mockInvoke).toHaveBeenCalledWith('backup_configure_agent', {
      url: 'https://backup.example.com/',
      token: 'append-tok',
      qualificationJson: TRUST_EXPORT,
    });
    const cmds = mockInvoke.mock.calls.map((c) => c[0]);
    expect(cmds).not.toContain('backup_install_schedule');
    expect(cmds).not.toContain('backup_uninstall_schedule');
  });

  it('Save is disabled until BOTH the URL and the trust export are present', async () => {
    mockInvoke.mockImplementation((cmd: string) =>
      cmd === 'backup_status' ? Promise.resolve(statusPayload()) : Promise.resolve({}),
    );
    render(BackupWizard);
    await waitFor(() => screen.getByText(/Backup server/));
    await fireEvent.click(screen.getByText(/Backup server/));
    const save = screen.getByTestId('save-target-config') as HTMLButtonElement;
    expect(save.disabled).toBe(true);
    await fireEvent.input(screen.getByLabelText('Target URL'), {
      target: { value: 'https://backup.example.com/' },
    });
    expect(save.disabled).toBe(true); // export still missing
    await fireEvent.input(screen.getByLabelText(/Admin trust export/), {
      target: { value: TRUST_EXPORT },
    });
    expect(save.disabled).toBe(false);
  });

  it('a rejected export is an honest error; nothing is saved', async () => {
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') return Promise.resolve(statusPayload());
      if (cmd === 'backup_configure_agent')
        return Promise.reject(new Error('trust export rejected: unknown field "verifier_token"'));
      return Promise.resolve({});
    });
    render(BackupWizard);
    await waitFor(() => screen.getByText(/Backup server/));
    await fireEvent.click(screen.getByText(/Backup server/));
    await fireEvent.input(screen.getByLabelText('Target URL'), {
      target: { value: 'https://backup.example.com/' },
    });
    await fireEvent.input(screen.getByLabelText('Append token'), {
      target: { value: 'append-tok' },
    });
    const bad = TRUST_EXPORT.replace('"scope"', '"verifier_token":"sekret","scope"');
    await fireEvent.input(screen.getByLabelText(/Admin trust export/), {
      target: { value: bad },
    });
    await fireEvent.click(screen.getByTestId('save-target-config'));
    await waitFor(() => screen.getByText(/trust export rejected/));
    expect(screen.queryByTestId('saved-config')).toBeNull();
  });

  it('first run renders the QUEUED outcome honestly — not "verified", not a boolean pass', async () => {
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') return Promise.resolve(statusPayload());
      if (cmd === 'backup_configure_agent')
        return Promise.resolve({
          configured: true,
          targetId: '0f0e0d0c-0b0a-4901-8201-030405060708',
          scope: 'DEVICE',
        });
      if (cmd === 'backup_run_now')
        return Promise.resolve({ outcome: 'awaitingVerification', statusWriteFailed: false });
      return Promise.resolve({});
    });
    render(BackupWizard);
    await waitFor(() => screen.getByText(/Backup server/));

    // Walk to the first-run step: destination (agent via saved config is
    // complex here — use folder path probe-free path is also complex, so
    // drive the agent path with stored token absent but token entered).
    await fireEvent.click(screen.getByText(/Backup server/));
    await fireEvent.input(screen.getByLabelText('Target URL'), {
      target: { value: 'https://backup.example.com/' },
    });
    await fireEvent.input(screen.getByLabelText('Append token'), {
      target: { value: 'append-tok' },
    });
    await fireEvent.input(screen.getByLabelText(/Admin trust export/), {
      target: { value: TRUST_EXPORT },
    });
    await fireEvent.click(screen.getByTestId('save-target-config'));
    await waitFor(() => screen.getByTestId('saved-config'));

    // escrow: already escrowed + confirm sheet retention
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    await waitFor(() => screen.getByText(/already set up on this computer/));
    await fireEvent.click(screen.getByLabelText(/I still have my printed recovery sheet/));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));

    // schedule step: skip is NOT offered on macOS-supported builds
    // without installing — but Continue must still allow reaching the
    // first-run step when no schedule is desired? The step requires
    // scheduleStepOk; on supported builds the honest path is install.
    // For this test, exercise the run itself via the visible button
    // only when reachable; otherwise install a synthetic schedule.
    await waitFor(() => screen.getByText('When should backups run?'));
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') return Promise.resolve(statusPayload());
      if (cmd === 'backup_run_now')
        return Promise.resolve({ outcome: 'awaitingVerification', statusWriteFailed: false });
      if (cmd === 'backup_install_schedule') return Promise.resolve('scheduled');
      return Promise.resolve({});
    });
    await fireEvent.click(screen.getByRole('button', { name: 'Turn on daily backups' }));
    await waitFor(() => {
      const btn = screen.getByRole('button', { name: 'Continue' }) as HTMLButtonElement;
      expect(btn.disabled).toBe(false);
    });
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    await waitFor(() => screen.getByRole('button', { name: 'Back up now' }));

    await fireEvent.click(screen.getByRole('button', { name: 'Back up now' }));
    await waitFor(() => screen.getByTestId('queued-message'));
    const queuedText = (screen.getByTestId('queued-message').textContent ?? '').replace(/\s+/g, ' ');
    expect(queuedText).toContain('Upload queued');
    expect(queuedText).toContain('Not verified yet');
  });
});

// ── Stage09 P3/P4/P7: neutral pending cue, statusWriteFailed gating,
// same-screen refresh recovery, live announcements ─────────────────────

describe('BackupWizard (Stage09 P3/P4/P7)', () => {
  function agentMocks(run: () => Promise<unknown>, status: () => Promise<unknown> = () => Promise.resolve(statusPayload())) {
    return (cmd: string) => {
      if (cmd === 'backup_status') return status();
      if (cmd === 'backup_run_now') return run();
      if (cmd === 'backup_install_schedule') return Promise.resolve('scheduled');
      if (cmd === 'backup_configure_agent')
        return Promise.resolve({
          configured: true,
          targetId: '0f0e0d0c-0b0a-4901-8201-030405060708',
          scope: 'DEVICE',
        });
      return Promise.resolve({});
    };
  }

  /** Drive the real wizard to the first-run step and click Back up now. */
  async function driveToFirstRunAndRun(run: () => Promise<unknown>, onDone: () => void = () => {}) {
    mockInvoke.mockImplementation(agentMocks(run));
    render(BackupWizard, { onDone });
    await waitFor(() => screen.getByText(/Backup server/));
    await fireEvent.click(screen.getByText(/Backup server/));
    await fireEvent.input(screen.getByLabelText('Target URL'), {
      target: { value: 'https://backup.example.com/' },
    });
    await fireEvent.input(screen.getByLabelText('Append token'), {
      target: { value: 'append-tok' },
    });
    await fireEvent.input(screen.getByLabelText(/Admin trust export/), {
      target: { value: TRUST_EXPORT },
    });
    await fireEvent.click(screen.getByTestId('save-target-config'));
    await waitFor(() => screen.getByTestId('saved-config'));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    await waitFor(() => screen.getByText(/already set up on this computer/));
    await fireEvent.click(screen.getByLabelText(/I still have my printed recovery sheet/));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    await waitFor(() => screen.getByText('When should backups run?'));
    await fireEvent.click(screen.getByRole('button', { name: 'Turn on daily backups' }));
    await waitFor(() => {
      const btn = screen.getByRole('button', { name: 'Continue' }) as HTMLButtonElement;
      expect(btn.disabled).toBe(false);
    });
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    await waitFor(() => screen.getByRole('button', { name: 'Back up now' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Back up now' }));
  }

  it('P3: the queued outcome is a NEUTRAL pending cue — .pending class, no ✓ glyph, role=status — while verified keeps the distinct .ok success cue', async () => {
    await driveToFirstRunAndRun(() =>
      Promise.resolve({ outcome: 'awaitingVerification', statusWriteFailed: false }),
    );
    await waitFor(() => screen.getByTestId('queued-message'));
    const queued = screen.getByTestId('queued-message');
    expect(queued.className).toContain('pending');
    expect(queued.className).not.toContain('ok');
    expect(queued.textContent).not.toContain('✓');
    expect(queued.getAttribute('role')).toBe('status');
    // The verified outcome stays a DISTINCT success cue.
    expect(queued.className).not.toBe('ok');
    expect(screen.queryByTestId('status-write-failed')).toBeNull();
  });

  it('P3/P7 unchanged positive: verified (no write failure) keeps the ✓ success cue and a role=status announcement', async () => {
    await driveToFirstRunAndRun(() =>
      Promise.resolve({ outcome: 'verified', statusWriteFailed: false }),
    );
    await waitFor(() => screen.getByTestId('verified-message'));
    const verified = screen.getByTestId('verified-message');
    expect(verified.className).toContain('ok');
    expect(verified.textContent).toContain('✓');
    expect(verified.getAttribute('role')).toBe('status');
  });

  it('P4: verified + statusWriteFailed shows the warning, the same-screen Refresh, and NEVER Done/onDone', async () => {
    const onDone = vi.fn();
    await driveToFirstRunAndRun(
      () => Promise.resolve({ outcome: 'verified', statusWriteFailed: true }),
      onDone,
    );
    await waitFor(() => screen.getByTestId('status-write-failed'));
    const warning = screen.getByTestId('status-write-failed');
    expect(warning.getAttribute('role')).toBe('alert');
    expect(warning.textContent).toContain('saving its status FAILED');
    // No completion affordance of ANY kind for the uncertain attempt.
    expect(screen.queryByRole('button', { name: 'Done' })).toBeNull();
    expect(onDone).not.toHaveBeenCalled();
    // Same-screen recovery affordances: read-only refresh + rerun + Back.
    expect(screen.getByTestId('refresh-backup-status')).toBeTruthy();
    const rerun = screen.getByRole('button', { name: 'Back up now' }) as HTMLButtonElement;
    expect(rerun.disabled).toBe(false);
    expect(screen.getByRole('button', { name: 'Back' })).toBeTruthy();
  });

  it('P4: queued + statusWriteFailed ALSO never shows Done (either outcome gated)', async () => {
    const onDone = vi.fn();
    await driveToFirstRunAndRun(
      () => Promise.resolve({ outcome: 'awaitingVerification', statusWriteFailed: true }),
      onDone,
    );
    await waitFor(() => screen.getByTestId('status-write-failed'));
    expect(screen.queryByRole('button', { name: 'Done' })).toBeNull();
    expect(onDone).not.toHaveBeenCalled();
  });

  it('P4: Refresh shows the latest saved facts but NEVER clears the warning or re-enables Done', async () => {
    const onDone = vi.fn();
    await driveToFirstRunAndRun(
      () => Promise.resolve({ outcome: 'verified', statusWriteFailed: true }),
      onDone,
    );
    await waitFor(() => screen.getByTestId('status-write-failed'));

    // The saved status shows a real verified point.
    mockInvoke.mockImplementation(
      agentMocks(
        () => Promise.resolve({ outcome: 'verified', statusWriteFailed: true }),
        () =>
          Promise.resolve(
            statusPayload({
              everRan: true,
              retentionQualified: true,
              verifiedRecoveryPoint: {
                snapshotId: 'snap-saved',
                verifiedAt: new Date().toISOString(),
                scope: 'DEVICE',
                coverage: {
                  scope: 'DEVICE', required: 1, captured: 1, excludedRemote: 0, pending: 0,
                  missingRequired: 0, unknown: 0, audioFree: 0, pendingReservations: 0, recordingCount: 1,
                },
                envelopeSha256: 'a'.repeat(64),
                anchorGeneration: 1,
                destinationKind: 'folder',
                rootId: 'r',
                retentionQualified: true,
                commitSequence: 1,
                evidenceSha256: null,
              },
            }),
          ),
      ),
    );
    await fireEvent.click(screen.getByTestId('refresh-backup-status'));
    await waitFor(() => screen.getByTestId('refreshed-status'));
    expect(screen.getByTestId('refreshed-status').textContent).toContain('snap-saved');
    expect(screen.getByTestId('refreshed-status').getAttribute('role')).toBe('status');
    // The refresh did NOT repair anything: the warning stays, Done stays
    // hidden, onDone stays uncalled.
    expect(screen.getByTestId('status-write-failed')).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Done' })).toBeNull();
    expect(onDone).not.toHaveBeenCalled();
    expect(mockInvoke).toHaveBeenCalledWith('backup_status');
    // No new backend 'mark successful' command was invented: only the
    // read-only status read ran besides the original run.
    const cmds = mockInvoke.mock.calls.map((c) => c[0]);
    expect(cmds).not.toContain('backup_mark_successful');
  });

  it('P4: a rejected refresh is an honest error; a retried refresh works on the SAME mounted wizard', async () => {
    await driveToFirstRunAndRun(() =>
      Promise.resolve({ outcome: 'awaitingVerification', statusWriteFailed: true }),
    );
    await waitFor(() => screen.getByTestId('status-write-failed'));

    let reject = true;
    mockInvoke.mockImplementation(
      agentMocks(
        () => Promise.resolve({ outcome: 'awaitingVerification', statusWriteFailed: true }),
        () =>
          reject
            ? Promise.reject(new Error('ipc refused'))
            : Promise.resolve(statusPayload({ everRan: true })),
      ),
    );
    await fireEvent.click(screen.getByTestId('refresh-backup-status'));
    await waitFor(() => screen.getByTestId('refresh-error'));
    const err = screen.getByTestId('refresh-error');
    expect(err.getAttribute('role')).toBe('alert');
    expect(err.textContent).toContain('ipc refused');
    // The warning survived the failed refresh.
    expect(screen.getByTestId('status-write-failed')).toBeTruthy();

    reject = false;
    await fireEvent.click(screen.getByTestId('refresh-backup-status'));
    await waitFor(() => screen.getByTestId('refreshed-status'));
    expect(screen.queryByTestId('refresh-error')).toBeNull();
    expect(screen.getByTestId('status-write-failed')).toBeTruthy();
  });

  it('P4: only a NEW run WITHOUT a status-write failure re-enables ordinary Done (and invokes onDone)', async () => {
    const onDone = vi.fn();
    let runs = 0;
    await driveToFirstRunAndRun(
      () =>
        ++runs === 1
          ? Promise.resolve({ outcome: 'verified', statusWriteFailed: true })
          : Promise.resolve({ outcome: 'verified', statusWriteFailed: false }),
      onDone,
    );
    await waitFor(() => screen.getByTestId('status-write-failed'));
    expect(screen.queryByRole('button', { name: 'Done' })).toBeNull();

    // Rerun on the SAME mounted wizard → an actual clean result.
    await fireEvent.click(screen.getByRole('button', { name: 'Back up now' }));
    await waitFor(() => screen.getByTestId('verified-message'));
    expect(screen.queryByTestId('status-write-failed')).toBeNull();
    const done = screen.getByRole('button', { name: 'Done' }) as HTMLButtonElement;
    expect(done.disabled).toBe(false);
    await fireEvent.click(done);
    expect(onDone).toHaveBeenCalled();
  });

  it('P4: a NEW FAILED run result still never shows Done', async () => {
    const onDone = vi.fn();
    let runs = 0;
    await driveToFirstRunAndRun(
      () =>
        ++runs === 1
          ? Promise.resolve({ outcome: 'verified', statusWriteFailed: true })
          : Promise.resolve({ outcome: 'failed', statusWriteFailed: false }),
      onDone,
    );
    await waitFor(() => screen.getByTestId('status-write-failed'));
    await fireEvent.click(screen.getByRole('button', { name: 'Back up now' }));
    await waitFor(() => screen.getByTestId('failed-message'));
    expect(screen.getByTestId('failed-message').getAttribute('role')).toBe('alert');
    expect(screen.queryByRole('button', { name: 'Done' })).toBeNull();
    expect(onDone).not.toHaveBeenCalled();
  });

  it('P4: a delayed STALE refresh reply from before a newer run result is ignored', async () => {
    const onDone = vi.fn();
    let runs = 0;
    await driveToFirstRunAndRun(
      () =>
        ++runs === 1
          ? Promise.resolve({ outcome: 'verified', statusWriteFailed: true })
          : Promise.resolve({ outcome: 'verified', statusWriteFailed: false }),
      onDone,
    );
    await waitFor(() => screen.getByTestId('status-write-failed'));

    // A refresh whose reply stays pending…
    let resolveStatus: ((v: unknown) => void) | undefined;
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_run_now')
        return Promise.resolve({ outcome: 'verified', statusWriteFailed: false });
      if (cmd === 'backup_status')
        return new Promise((resolve) => {
          resolveStatus = resolve;
        });
      return Promise.resolve({});
    });
    await fireEvent.click(screen.getByTestId('refresh-backup-status'));
    await new Promise((r) => setTimeout(r, 0));

    // …the NEWER run result lands first…
    await fireEvent.click(screen.getByRole('button', { name: 'Back up now' }));
    await waitFor(() => screen.getByTestId('verified-message'));
    expect(screen.getByRole('button', { name: 'Done' })).toBeTruthy();

    // …then the OLD refresh reply arrives LAST: it must be dropped —
    // no refreshed-status line appears to contradict the new result.
    resolveStatus?.(statusPayload({ everRan: true }));
    await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));
    expect(screen.queryByTestId('refreshed-status')).toBeNull();
    expect(screen.getByTestId('verified-message')).toBeTruthy();
  });

  it('P4 reentrancy: Back up now is disabled while the job is running (controlled double-click)', async () => {
    let resolveRun: ((v: unknown) => void) | undefined;
    await driveToFirstRunAndRun(
      () => new Promise((resolve) => (resolveRun = resolve)),
    );
    // The control shows its in-flight label and is disabled…
    const runBtn = screen.getByRole('button', { name: /Running…/ }) as HTMLButtonElement;
    await waitFor(() => expect(runBtn.disabled).toBe(true));
    resolveRun?.({ outcome: 'verified', statusWriteFailed: false });
    await waitFor(() => expect(runBtn.disabled).toBe(false));
    expect(screen.getByRole('button', { name: 'Back up now' })).toBeTruthy();
  });

  it('P7: skipped announces as an alert, never a success', async () => {
    await driveToFirstRunAndRun(() =>
      Promise.resolve({ outcome: 'skipped', statusWriteFailed: false }),
    );
    await waitFor(() => screen.getByTestId('skipped-message'));
    const skipped = screen.getByTestId('skipped-message');
    expect(skipped.getAttribute('role')).toBe('alert');
    expect(skipped.className).toContain('err');
  });

  it('P7: saved configuration announces via role=status and a rejected save via role=alert', async () => {
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') return Promise.resolve(statusPayload());
      if (cmd === 'backup_configure_agent')
        return Promise.reject(new Error('trust export rejected: unknown field "verifier_token"'));
      return Promise.resolve({});
    });
    render(BackupWizard);
    await waitFor(() => screen.getByText(/Backup server/));
    await fireEvent.click(screen.getByText(/Backup server/));
    await fireEvent.input(screen.getByLabelText('Target URL'), {
      target: { value: 'https://backup.example.com/' },
    });
    const bad = TRUST_EXPORT.replace('"scope"', '"verifier_token":"sekret","scope"');
    await fireEvent.input(screen.getByLabelText(/Admin trust export/), {
      target: { value: bad },
    });
    await fireEvent.click(screen.getByTestId('save-target-config'));
    await waitFor(() => screen.getByTestId('save-error'));
    expect(screen.getByTestId('save-error').getAttribute('role')).toBe('alert');
  });

  it('ONB-03: refreshes settings.load() after backup_configure_agent and backup_install_schedule', async () => {
    mockOpen.mockResolvedValue('/Volumes/ClinicUSB');
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') return Promise.resolve(statusPayload({ scheduleSupported: true }));
      if (cmd === 'backup_configure_agent')
        return Promise.resolve({ configured: true, targetId: 'target-12345678', scope: 'DEVICE' });
      if (cmd === 'backup_test_destination')
        return Promise.resolve({ writable: true, freeBytes: 50e9, problem: null });
      if (cmd === 'backup_install_schedule') return Promise.resolve('installed');
      return Promise.resolve({});
    });

    render(BackupWizard);
    await waitFor(() => screen.getByText(/Backup server/));
    await fireEvent.click(screen.getByText(/Backup server/));
    await fireEvent.input(screen.getByLabelText('Target URL'), {
      target: { value: 'https://backup.example.com/' },
    });
    await fireEvent.input(screen.getByLabelText(/Admin trust export/), {
      target: { value: TRUST_EXPORT },
    });
    await fireEvent.click(screen.getByTestId('save-target-config'));
    await waitFor(() => screen.getByTestId('saved-config'));
    expect(mockSettingsLoad).toHaveBeenCalledTimes(1);

    // Switch to folder, advance through escrow to schedule, install schedule.
    await fireEvent.click(screen.getByText('USB or external drive'));
    await waitFor(() => screen.getByText(/FerriScribe can write here/));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    await waitFor(() => screen.getByText(/Print your recovery key/));
    await fireEvent.click(screen.getByLabelText(/I still have my printed recovery sheet/));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    await waitFor(() => screen.getByRole('button', { name: 'Turn on daily backups' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Turn on daily backups' }));
    await waitFor(() => screen.getByText(/Daily backups scheduled/));
    expect(mockSettingsLoad).toHaveBeenCalledTimes(2);
  });

  it('ONB-18: on non-macOS (!scheduleSupported), persists folder via backup_configure_folder and applies committed AppConfig', async () => {
    const committedCfg = { backup_dest_path: '/mnt/usb-backup' };
    mockOpen.mockResolvedValue('/mnt/usb-backup');
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') return Promise.resolve(statusPayload({ scheduleSupported: false }));
      if (cmd === 'backup_test_destination')
        return Promise.resolve({ writable: true, freeBytes: 25e9, problem: null });
      if (cmd === 'backup_configure_folder') return Promise.resolve(committedCfg);
      return Promise.resolve({});
    });

    render(BackupWizard);
    await waitFor(() => screen.getByText('USB or external drive'));
    await fireEvent.click(screen.getByText('USB or external drive'));
    await waitFor(() => screen.getByText(/FerriScribe can write here/));

    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    await waitFor(() => screen.getByText(/Print your recovery key/));

    expect(mockInvoke).toHaveBeenCalledWith('backup_configure_folder', {
      destPath: '/mnt/usb-backup',
    });
    expect(mockApplyCommitted).toHaveBeenCalledWith(committedCfg);
  });
});

describe('BackupWizard (backup pipeline hardening regressions)', () => {
  it('P1 #19 & P2 #9: blocks Continue on unsaved agent inputs (incl. non-macOS) and clears agentToken after Save', async () => {
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') return Promise.resolve(statusPayload({ scheduleSupported: false }));
      if (cmd === 'backup_configure_agent')
        return Promise.resolve({
          configured: true,
          targetId: '0f0e0d0c-0b0a-4901-8201-030405060708',
          scope: 'DEVICE',
        });
      return Promise.resolve({});
    });
    render(BackupWizard);
    await waitFor(() => screen.getByText(/Backup server/));
    await fireEvent.click(screen.getByText(/Backup server/));
    await fireEvent.input(screen.getByLabelText('Target URL'), {
      target: { value: 'https://backup.example.com/' },
    });
    const tokenInput = screen.getByLabelText('Append token') as HTMLInputElement;
    await fireEvent.input(tokenInput, { target: { value: 'append-tok' } });

    // Even with URL + token filled, Continue MUST stay disabled until saved.
    const continueBtn = screen.getByRole('button', { name: 'Continue' }) as HTMLButtonElement;
    expect(continueBtn.disabled).toBe(true);
    expect(screen.getByTestId('agent-save-required-hint')).toBeTruthy();

    await fireEvent.input(screen.getByLabelText(/Admin trust export/), {
      target: { value: TRUST_EXPORT },
    });
    expect(continueBtn.disabled).toBe(true);

    await fireEvent.click(screen.getByTestId('save-target-config'));
    await waitFor(() => screen.getByTestId('saved-config'));
    expect(continueBtn.disabled).toBe(false);
    // P2 #9: token cleared from DOM input after successful save.
    expect(tokenInput.value).toBe('');
  });

  it('P1 #16 & P1 #17: reads hasAppendToken from BackupStatus and invalidates savedConfig/probe/stored-token reuse on agentUrl edit', async () => {
    const { settings } = await import('../../stores/settings.svelte');
    settings.state.backup_target_url = 'https://backup.example.com/';
    settings.state.backup_append_token = null; // scrubbed from IPC

    try {
      mockInvoke.mockImplementation((cmd: string) => {
        if (cmd === 'backup_status')
          return Promise.resolve(
            statusPayload({
              destinationKind: 'agent',
              hasAppendToken: true,
              sourceQualificationConfigured: true,
            }),
          );
        if (cmd === 'backup_test_agent')
          return Promise.resolve({ ok: true, problem: null, qualified: true });
        return Promise.resolve({});
      });

      render(BackupWizard);
      await waitFor(() => {
        const urlInput = screen.getByLabelText('Target URL') as HTMLInputElement;
        expect(urlInput.value).toBe('https://backup.example.com/');
      });

      // Already-configured qualified agent with status.hasAppendToken=true allows Continue
      // even though settings.state.backup_append_token is null.
      const continueBtn = screen.getByRole('button', { name: 'Continue' }) as HTMLButtonElement;
      expect(continueBtn.disabled).toBe(false);

      // Run a probe, then edit agentUrl: probe and stored-token reuse MUST both invalidate.
      await fireEvent.click(screen.getByRole('button', { name: 'Test connection' }));
      await waitFor(() => screen.getByText(/Backup server reachable/));

      await fireEvent.input(screen.getByLabelText('Target URL'), {
        target: { value: 'https://evil.example.com/' },
      });
      expect(continueBtn.disabled).toBe(true);
      expect(screen.queryByText(/Backup server reachable/)).toBeNull();
    } finally {
      settings.state.backup_target_url = null;
      settings.state.backup_append_token = null;
    }
  });

  it('P1 #18: skipEscrow defaults to false so Continue stays disabled until clinician confirms or regenerates', async () => {
    mockOpen.mockResolvedValue('/Volumes/ClinicUSB');
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') return Promise.resolve(statusPayload({ wrappingKeyPresent: true }));
      if (cmd === 'backup_test_destination')
        return Promise.resolve({ writable: true, freeBytes: 25e9, problem: null });
      return Promise.resolve({});
    });

    render(BackupWizard);
    await waitFor(() => screen.getByText('USB or external drive'));
    await fireEvent.click(screen.getByText('USB or external drive'));
    await waitFor(() => screen.getByText(/FerriScribe can write here/));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    await waitFor(() => screen.getByText(/already set up on this computer/));

    const checkbox = screen.getByLabelText(/I still have my printed recovery sheet/) as HTMLInputElement;
    const continueBtn = screen.getByRole('button', { name: 'Continue' }) as HTMLButtonElement;
    expect(checkbox.checked).toBe(false);
    expect(continueBtn.disabled).toBe(true);
    // Replacement-file generator is visible while unchecked.
    expect(screen.getByRole('button', { name: 'Generate recovery files' })).toBeTruthy();

    await fireEvent.click(checkbox);
    expect(continueBtn.disabled).toBe(false);
  });

  it('P2 #7: Step 2 surfaces escrowError and stays retryable if escrowVerify fails after escrowInit', async () => {
    mockOpen.mockResolvedValueOnce('/Volumes/ClinicUSB').mockResolvedValueOnce('/Users/doc/Desktop');
    let verifyFail = true;
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status')
        return Promise.resolve(statusPayload({ wrappingKeyPresent: false }));
      if (cmd === 'backup_test_destination')
        return Promise.resolve({ writable: true, freeBytes: 25e9, problem: null });
      if (cmd === 'backup_escrow_init')
        return Promise.resolve({
          sheetPath: '/Users/doc/Desktop/recovery-sheet.txt',
          usbPath: '/Users/doc/Desktop/recovery-key.bin',
        });
      if (cmd === 'backup_escrow_verify')
        return verifyFail
          ? Promise.reject(new Error('keychain access denied'))
          : Promise.resolve('escrow artifact verified');
      return Promise.resolve({});
    });

    render(BackupWizard);
    await waitFor(() => screen.getByText('USB or external drive'));
    await fireEvent.click(screen.getByText('USB or external drive'));
    await waitFor(() => screen.getByText(/FerriScribe can write here/));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    await waitFor(() => screen.getByText(/Print your recovery key/));

    await fireEvent.click(screen.getByRole('button', { name: /Choose where to save/ }));
    await waitFor(() => screen.getByText('/Users/doc/Desktop'));
    await fireEvent.click(screen.getByRole('button', { name: 'Generate recovery files' }));

    await waitFor(() => screen.getByTestId('escrow-error'));
    expect(screen.getByTestId('escrow-error').textContent).toContain('keychain access denied');
    // Not dead-ended: Generate button is still present and Continue stays disabled.
    const genBtn = screen.getByRole('button', { name: 'Generate recovery files' }) as HTMLButtonElement;
    expect(genBtn.disabled).toBe(false);
    expect((screen.getByRole('button', { name: 'Continue' }) as HTMLButtonElement).disabled).toBe(true);

    // Retry succeeds and shows verified paths.
    verifyFail = false;
    await fireEvent.click(genBtn);
    await waitFor(() => screen.getByText(/Recovery files written and verified/));
    expect(screen.queryByTestId('escrow-error')).toBeNull();
  });

  it('P2 #9: defaults schedSupported=false on mount fetch failure, protects user input from slow mount, and avoids Invalid Date in refreshBackupStatus', async () => {
    // 1. Mount status failure defaults schedSupported to false (does not lock non-macOS users).
    mockOpen.mockResolvedValue('/mnt/usb');
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') return Promise.reject(new Error('status offline'));
      if (cmd === 'backup_test_destination')
        return Promise.resolve({ writable: true, freeBytes: 10e9, problem: null });
      if (cmd === 'backup_configure_folder')
        return Promise.resolve({ backup_dest_path: '/mnt/usb' });
      return Promise.resolve({});
    });
    render(BackupWizard);
    await waitFor(() => screen.getByText('USB or external drive'));
    await fireEvent.click(screen.getByText('USB or external drive'));
    await waitFor(() => screen.getByText(/FerriScribe can write here/));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    // Because schedSupported stayed false, folder was persisted via backup_configure_folder.
    await waitFor(() =>
      expect(mockInvoke).toHaveBeenCalledWith('backup_configure_folder', { destPath: '/mnt/usb' }),
    );
    cleanup();
    mockInvoke.mockReset();

    // 2. Slow mount reply must NOT overwrite user's chosen destination.
    let resolveStatus: ((v: unknown) => void) | undefined;
    mockOpen.mockResolvedValue('/Volumes/MyDrive');
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status')
        return new Promise((r) => {
          resolveStatus = r;
        });
      if (cmd === 'backup_test_destination')
        return Promise.resolve({ writable: true, freeBytes: 10e9, problem: null });
      return Promise.resolve({});
    });
    render(BackupWizard);
    await fireEvent.click(screen.getByText('USB or external drive'));
    await waitFor(() => screen.getByText(/FerriScribe can write here/));
    resolveStatus?.(
      statusPayload({
        destinationKind: 'agent',
        hasAppendToken: true,
        sourceQualificationConfigured: true,
      }),
    );
    await new Promise((r) => setTimeout(r, 0));
    expect(screen.queryByLabelText('Target URL')).toBeNull();
    expect(screen.getAllByText('/Volumes/MyDrive').length).toBeGreaterThan(0);
    cleanup();
    mockInvoke.mockReset();

    // 3. Malformed verifiedAt in Refresh backup status renders "unknown time", never "Invalid Date".
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status')
        return Promise.resolve(
          statusPayload({
            scheduleSupported: false,
            wrappingKeyPresent: true,
            retentionQualified: true,
            verifiedRecoveryPoint: {
              snapshotId: 'snap-malformed',
              verifiedAt: 'not-a-timestamp',
              scope: 'DEVICE',
              coverage: {
                scope: 'DEVICE', required: 1, captured: 1, excludedRemote: 0, pending: 0,
                missingRequired: 0, unknown: 0, audioFree: 0, pendingReservations: 0, recordingCount: 1,
              },
              envelopeSha256: 'a'.repeat(64),
              anchorGeneration: 1,
              destinationKind: 'folder',
              rootId: 'r',
              retentionQualified: true,
              commitSequence: 1,
              evidenceSha256: null,
            },
          }),
        );
      if (cmd === 'backup_test_destination')
        return Promise.resolve({ writable: true, freeBytes: 10e9, problem: null });
      if (cmd === 'backup_configure_folder')
        return Promise.resolve({ backup_dest_path: '/Volumes/MyDrive' });
      if (cmd === 'backup_run_now')
        return Promise.resolve({ outcome: 'verified', statusWriteFailed: true });
      return Promise.resolve({});
    });
    mockOpen.mockResolvedValue('/Volumes/MyDrive');
    render(BackupWizard);
    await fireEvent.click(screen.getByText('USB or external drive'));
    await waitFor(() => screen.getByText(/FerriScribe can write here/));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    await waitFor(() => screen.getByLabelText(/I still have my printed recovery sheet/));
    await fireEvent.click(screen.getByLabelText(/I still have my printed recovery sheet/));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    await waitFor(() => screen.getByText('When should backups run?'));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    await waitFor(() => screen.getByRole('button', { name: 'Back up now' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Back up now' }));
    await waitFor(() => screen.getByTestId('refresh-backup-status'));
    await fireEvent.click(screen.getByTestId('refresh-backup-status'));
    await waitFor(() => screen.getByTestId('refreshed-status'));
    const txt = screen.getByTestId('refreshed-status').textContent ?? '';
    expect(txt).toContain('unknown time');
    expect(txt).not.toContain('Invalid Date');
  });

  it('U4: formats structured AppError cleanly (never [object Object]), distinguishes USB vs local folder cards, and warns on internal drive', async () => {
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') return Promise.resolve(statusPayload());
      if (cmd === 'backup_test_destination') {
        return Promise.resolve({
          writable: true,
          freeBytes: 512 * 1024 * 1024, // 512 MB (must NOT show "0 GB free")
          problem: null,
          isInsideAppData: false,
          isRemovableVolume: false,
          estimatedBackupBytes: 400 * 1024 * 1024,
        });
      }
      if (cmd === 'backup_configure_agent') {
        return Promise.reject({ kind: 'InvalidInput', message: 'Structured backend refusal' });
      }
      return Promise.resolve({});
    });
    mockOpen.mockResolvedValue('/Users/doc/Backups');

    render(BackupWizard);
    await fireEvent.click(screen.getByTestId('card-local-folder'));
    await waitFor(() => screen.getByTestId('folder-probe-ok'));

    // Distinct card highlight: local folder selected, USB NOT selected.
    expect(screen.getByTestId('card-local-folder').className).toContain('selected');
    expect(screen.getByTestId('card-usb').className).not.toContain('selected');
    // Human-readable MB formatting + tight space + internal drive warnings.
    expect(screen.getByTestId('folder-probe-ok').textContent).toContain('512 MB free');
    expect(screen.getByTestId('low-space-warning')).toBeTruthy();
    expect(screen.getByTestId('internal-drive-warning')).toBeTruthy();

    // Structured AppError renders message, never [object Object].
    await fireEvent.click(screen.getByTestId('card-agent'));
    await fireEvent.input(screen.getByLabelText('Target URL'), {
      target: { value: 'https://backup.clinic.test' },
    });
    await fireEvent.input(screen.getByLabelText(/Admin trust export/), {
      target: { value: TRUST_EXPORT },
    });
    await fireEvent.click(screen.getByTestId('save-target-config'));
    const err = await screen.findByTestId('save-error');
    expect(err.textContent).toContain('Structured backend refusal');
    expect(err.textContent).not.toContain('[object Object]');
  });

  it('U4: Step 2 native same-volume guard blocks generation until acknowledged and Step 3 Manual-only uninstalls existing schedule (withholding success on failure)', async () => {
    let uninstallShouldFail = true;
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') {
        return Promise.resolve(
          statusPayload({
            scheduleSupported: true,
            scheduleInstalled: true,
            wrappingKeyPresent: false,
          }),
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
      if (cmd === 'backup_check_same_volume') {
        return Promise.resolve({ sameVolume: true, overlapsPath: false });
      }
      if (cmd === 'backup_escrow_init') {
        return Promise.resolve({
          sheetPath: '/Volumes/ClinicUSB/sheet.txt',
          usbPath: '/Volumes/ClinicUSB/key.escrow',
          recoveryDomain: 'a'.repeat(64),
        });
      }
      if (cmd === 'backup_escrow_verify') return Promise.resolve('verified');
      if (cmd === 'backup_uninstall_schedule') {
        if (uninstallShouldFail) {
          return Promise.reject({ kind: 'Config', message: 'launchctl unload refused' });
        }
        return Promise.resolve('Scheduled backup removed');
      }
      if (cmd === 'backup_configure_folder') {
        return Promise.resolve({ backup_dest_path: '/Volumes/ClinicUSB' });
      }
      return Promise.resolve({});
    });
    mockOpen.mockResolvedValue('/Volumes/ClinicUSB');

    render(BackupWizard);
    await waitFor(() =>
      expect(mockInvoke).toHaveBeenCalledWith('backup_status'),
    );
    await fireEvent.click(screen.getByTestId('card-usb'));
    await waitFor(() => screen.getByTestId('folder-probe-ok'));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));

    // Step 2: choose same volume → warning appears, Generate button stays disabled until ack.
    await fireEvent.click(screen.getByRole('button', { name: /Choose where to save/i }));
    await waitFor(() => screen.getByTestId('same-volume-warning'));
    const genBtn = screen.getByRole('button', { name: /Generate recovery files/i }) as HTMLButtonElement;
    expect(genBtn.disabled).toBe(true);

    await fireEvent.click(screen.getByTestId('same-volume-ack'));
    expect(genBtn.disabled).toBe(false);
    await fireEvent.click(genBtn);
    await waitFor(() => screen.getByLabelText(/I've printed the sheet/i));
    await fireEvent.click(screen.getByLabelText(/I've printed the sheet/i));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));

    // Step 3 (macOS with existing schedule): Manual-only MUST fail loudly when uninstall fails.
    await waitFor(() => screen.getByTestId('manual-only-btn'));
    await fireEvent.click(screen.getByTestId('manual-only-btn'));
    const schedErr = await screen.findByTestId('schedule-error');
    expect(schedErr.textContent).toContain('launchctl unload refused');
    expect(screen.queryByTestId('manual-only-confirmed')).toBeNull();

    // Retry once uninstall succeeds → succeeds and saves folder.
    uninstallShouldFail = false;
    await fireEvent.click(screen.getByTestId('manual-only-btn'));
    await waitFor(() => screen.getByTestId('manual-only-confirmed'));
    expect(mockInvoke).toHaveBeenCalledWith('backup_uninstall_schedule');
    expect(mockInvoke).toHaveBeenCalledWith('backup_configure_folder', {
      destPath: '/Volumes/ClinicUSB',
    });
  });

  it('U4: resolves Backup Server Step 1 <-> Step 2 deadlock by generating Recovery Key first and displaying recoveryDomain', async () => {
    const domain = 'f'.repeat(64);
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') {
        return Promise.resolve(
          statusPayload({ wrappingKeyPresent: false, recoveryDomain: null }),
        );
      }
      if (cmd === 'backup_escrow_init') {
        return Promise.resolve({
          sheetPath: '/Users/doc/Desktop/sheet.txt',
          usbPath: '/Users/doc/Desktop/key.escrow',
          recoveryDomain: domain,
        });
      }
      if (cmd === 'backup_escrow_verify') return Promise.resolve('verified');
      return Promise.resolve({});
    });
    mockOpen.mockResolvedValue('/Users/doc/Desktop');

    render(BackupWizard);
    await waitFor(() => expect(mockInvoke).toHaveBeenCalledWith('backup_status'));
    await fireEvent.click(screen.getByTestId('card-agent'));
    await waitFor(() => screen.getByTestId('agent-create-key-first'));

    await fireEvent.click(screen.getByTestId('agent-create-key-first'));
    await fireEvent.click(screen.getByRole('button', { name: /Choose where to save/i }));
    await fireEvent.click(screen.getByRole('button', { name: /Generate recovery files/i }));
    await waitFor(() => screen.getByLabelText(/I've printed the sheet/i));
    await fireEvent.click(screen.getByLabelText(/I've printed the sheet/i));
    await fireEvent.click(screen.getByRole('button', { name: /Back to Backup Server/i }));

    const domainBox = await screen.findByTestId('recovery-domain-display');
    expect(domainBox.textContent).toContain(domain);
  });

  it('U4: disables Generate recovery files while same-volume check is in flight', async () => {
    let resolveSameVolume!: (value: { sameVolume: boolean; overlapsPath: boolean }) => void;
    const sameVolumePromise = new Promise<{ sameVolume: boolean; overlapsPath: boolean }>(
      (resolve) => {
        resolveSameVolume = resolve;
      },
    );

    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') return Promise.resolve(statusPayload({ wrappingKeyPresent: false }));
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
      if (cmd === 'backup_check_same_volume') return sameVolumePromise;
      return Promise.resolve({});
    });
    mockOpen.mockResolvedValueOnce('/Volumes/ClinicUSB').mockResolvedValueOnce('/Volumes/ClinicUSB/key');

    render(BackupWizard);
    await waitFor(() => expect(mockInvoke).toHaveBeenCalledWith('backup_status'));
    await fireEvent.click(screen.getByTestId('card-usb'));
    await waitFor(() => screen.getByTestId('folder-probe-ok'));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));

    // Trigger folder pick; same-volume check remains pending.
    await fireEvent.click(screen.getByRole('button', { name: /Choose where to save/i }));
    await waitFor(() => screen.getByTestId('same-volume-checking'));

    const genBtn = screen.getByRole('button', {
      name: /Generate recovery files/i,
    }) as HTMLButtonElement;
    expect(genBtn.disabled).toBe(true);
    expect(mockInvoke).not.toHaveBeenCalledWith('backup_escrow_init', expect.anything());

    // Resolve with sameVolume: true → warning appears and button STILL stays disabled until acknowledged.
    resolveSameVolume({ sameVolume: true, overlapsPath: true });
    await waitFor(() => screen.getByTestId('same-volume-warning'));
    expect(genBtn.disabled).toBe(true);
  });

  it('U4: refreshes shared backupStatusStore after wizard mutations and failed first runs so stale Protected clears immediately', async () => {
    // Seed global store with a previously Protected destination.
    backupStatusStore.status = statusPayload({
      everRan: true,
      destinationKind: 'folder',
      destinationPresent: true,
      retentionQualified: true,
      destPath: '/Volumes/OldUSB',
      destDisplayName: 'OldUSB',
      pushedTo: '/Volumes/OldUSB',
    }) as never;

    let currentBackendStatus = statusPayload({
      everRan: true,
      destinationKind: 'folder',
      destinationPresent: true,
      retentionQualified: true,
      destPath: '/Volumes/OldUSB',
      destDisplayName: 'OldUSB',
      pushedTo: '/Volumes/OldUSB',
      scheduleSupported: false,
      wrappingKeyPresent: true,
    });

    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') return Promise.resolve({ ...currentBackendStatus });
      if (cmd === 'backup_configure_agent') {
        currentBackendStatus = statusPayload({
          everRan: false,
          destinationKind: 'agent',
          destinationPresent: false,
          retentionQualified: false,
          remoteVerificationState: 'noAnchor',
          sourceQualificationConfigured: true,
          hasAppendToken: true,
          targetUrl: 'https://backup.example.com/',
          destPath: null,
          destDisplayName: null,
          scheduleSupported: false,
          wrappingKeyPresent: true,
        });
        return Promise.resolve({
          configured: true,
          targetId: '0f0e0d0c-0b0a-4901-8201-030405060708',
          scope: 'DEVICE',
        });
      }
      if (cmd === 'backup_run_now') {
        currentBackendStatus = statusPayload({
          everRan: true,
          destinationKind: 'agent',
          destinationPresent: false,
          retentionQualified: false,
          remoteVerificationState: 'unavailable',
          lastAttemptOutcome: 'failed',
          lastAttemptFailure: 'connection refused',
          failureCode: 'network_unreachable',
          sourceQualificationConfigured: true,
          hasAppendToken: true,
          targetUrl: 'https://backup.example.com/',
          scheduleSupported: false,
          wrappingKeyPresent: true,
        });
        return Promise.resolve({ outcome: 'failed', statusWriteFailed: false });
      }
      return Promise.resolve({});
    });

    render(BackupWizard);
    await waitFor(() => screen.getByTestId('card-agent'));

    // Switching destination via Save target configuration immediately refreshes backupStatusStore.
    await fireEvent.click(screen.getByTestId('card-agent'));
    await fireEvent.input(screen.getByLabelText('Target URL'), {
      target: { value: 'https://backup.example.com/' },
    });
    await fireEvent.input(screen.getByLabelText('Append token'), {
      target: { value: 'tok-new' },
    });
    await fireEvent.input(screen.getByLabelText(/Admin trust export/), {
      target: { value: TRUST_EXPORT },
    });
    await fireEvent.click(screen.getByTestId('save-target-config'));

    await waitFor(() => {
      expect(backupStatusStore.status?.destinationKind).toBe('agent');
      expect(backupStatusStore.status?.retentionQualified).toBe(false);
    });

    // Advance to Step 4 and run a failing backup without clicking Done:
    // backupStatusStore must immediately reflect the failed run.
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    await fireEvent.click(screen.getByLabelText(/I still have my printed recovery sheet/i));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Back up now' }));

    await waitFor(() => {
      expect(backupStatusStore.status?.lastAttemptOutcome).toBe('failed');
      expect(backupStatusStore.status?.remoteVerificationState).toBe('unavailable');
    });
  });

  it('U4: still refreshes backupStatusStore when wizard unmounts while configureBackupAgent or installBackupSchedule is pending', async () => {
    // 1. Deferred configureBackupAgent with unmount before resolution.
    let resolveAgentSave!: (value: { configured: boolean; targetId: string; scope: string }) => void;
    const pendingAgentSave = new Promise<{ configured: boolean; targetId: string; scope: string }>(
      (resolve) => {
        resolveAgentSave = resolve;
      },
    );

    backupStatusStore.status = statusPayload({
      everRan: true,
      destinationKind: 'folder',
      destinationPresent: true,
      retentionQualified: true,
      destPath: '/Volumes/OldUSB',
      destDisplayName: 'OldUSB',
    }) as never;

    let backendStatus = statusPayload({
      everRan: true,
      destinationKind: 'folder',
      destinationPresent: true,
      retentionQualified: true,
      destPath: '/Volumes/OldUSB',
      destDisplayName: 'OldUSB',
      scheduleSupported: true,
      wrappingKeyPresent: true,
    });

    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') return Promise.resolve({ ...backendStatus });
      if (cmd === 'backup_configure_agent') return pendingAgentSave;
      return Promise.resolve({});
    });

    const first = render(BackupWizard);
    await waitFor(() => screen.getByTestId('card-agent'));
    await fireEvent.click(screen.getByTestId('card-agent'));
    await fireEvent.input(screen.getByLabelText('Target URL'), {
      target: { value: 'https://backup.example.com/' },
    });
    await fireEvent.input(screen.getByLabelText('Append token'), {
      target: { value: 'tok-unmount' },
    });
    await fireEvent.input(screen.getByLabelText(/Admin trust export/), {
      target: { value: TRUST_EXPORT },
    });
    await fireEvent.click(screen.getByTestId('save-target-config'));

    // Unmount Settings while configureBackupAgent is still in flight.
    first.unmount();

    // Commit finishes after unmount -> shared backupStatusStore MUST refresh.
    backendStatus = statusPayload({
      everRan: false,
      destinationKind: 'agent',
      destinationPresent: false,
      retentionQualified: false,
      remoteVerificationState: 'noAnchor',
      targetUrl: 'https://backup.example.com/',
      destPath: null,
      destDisplayName: null,
      scheduleSupported: true,
      wrappingKeyPresent: true,
    });
    resolveAgentSave({
      configured: true,
      targetId: '0f0e0d0c-0b0a-4901-8201-030405060708',
      scope: 'DEVICE',
    });

    await waitFor(() => {
      expect(backupStatusStore.status?.destinationKind).toBe('agent');
      expect(backupStatusStore.status?.retentionQualified).toBe(false);
    });

    // 2. Deferred installBackupSchedule with unmount before resolution.
    let resolveSchedule!: (value: string) => void;
    const pendingSchedule = new Promise<string>((resolve) => {
      resolveSchedule = resolve;
    });

    backupStatusStore.status = statusPayload({
      everRan: true,
      destinationKind: 'folder',
      destinationPresent: true,
      retentionQualified: true,
      destPath: '/Volumes/OldUSB',
      destDisplayName: 'OldUSB',
      scheduleSupported: true,
      wrappingKeyPresent: true,
    }) as never;

    backendStatus = statusPayload({
      everRan: true,
      destinationKind: 'folder',
      destinationPresent: true,
      retentionQualified: true,
      destPath: '/Volumes/OldUSB',
      destDisplayName: 'OldUSB',
      scheduleSupported: true,
      wrappingKeyPresent: true,
    });

    mockOpen.mockResolvedValue('/Volumes/NewUSB');
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') return Promise.resolve({ ...backendStatus });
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
      if (cmd === 'backup_install_schedule') return pendingSchedule;
      return Promise.resolve({});
    });

    const second = render(BackupWizard);
    await waitFor(() => screen.getByTestId('card-usb'));
    await fireEvent.click(screen.getByTestId('card-usb'));
    await waitFor(() => screen.getByTestId('folder-probe-ok'));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    await fireEvent.click(screen.getByLabelText(/I still have my printed recovery sheet/i));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Turn on daily backups' }));

    // Unmount Settings while installBackupSchedule is still in flight.
    second.unmount();

    backendStatus = statusPayload({
      everRan: false,
      destinationKind: 'folder',
      destinationPresent: true,
      retentionQualified: false,
      destPath: '/Volumes/NewUSB',
      destDisplayName: 'NewUSB',
      scheduleInstalled: true,
      scheduleSupported: true,
      wrappingKeyPresent: true,
    });
    resolveSchedule('Daily backup scheduled');

    await waitFor(() => {
      expect(backupStatusStore.status?.destPath).toBe('/Volumes/NewUSB');
      expect(backupStatusStore.status?.retentionQualified).toBe(false);
    });
  });

  it('Wave 2 U4: prints recovery sheet directly (escaped text, afterprint cleanup) and deletes BOTH local escrow artifacts after confirmation', async () => {
    const printSpy = vi.spyOn(window, 'print').mockImplementation(() => {});
    try {
      mockOpen
        .mockResolvedValueOnce('/Volumes/ClinicUSB')
        .mockResolvedValueOnce('/Users/doc/Desktop');
      mockInvoke.mockImplementation((cmd: string) => {
        if (cmd === 'backup_status') return Promise.resolve(statusPayload({ wrappingKeyPresent: false }));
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
        if (cmd === 'backup_check_same_volume') {
          return Promise.resolve({ sameVolume: false, overlapsPath: false });
        }
        if (cmd === 'backup_escrow_init') {
          return Promise.resolve({
            sheetPath: '/Users/doc/Desktop/ferriscribe-recovery-sheet.txt',
            usbPath: '/Users/doc/Desktop/ferriscribe-recovery-key.escrow',
            recoveryDomain: 'a'.repeat(64),
          });
        }
        if (cmd === 'backup_escrow_verify') return Promise.resolve('verified');
        if (cmd === 'backup_escrow_print_content') {
          return Promise.resolve('FerriScribe Backup Recovery Sheet\n<script>alert(1)</script>');
        }
        if (cmd === 'backup_delete_escrow_artifact') return Promise.resolve(undefined);
        return Promise.resolve({});
      });

      render(BackupWizard);
      await waitFor(() => screen.getByTestId('card-usb'));
      await fireEvent.click(screen.getByTestId('card-usb'));
      await waitFor(() => screen.getByTestId('folder-probe-ok'));
      await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));

      await fireEvent.click(screen.getByRole('button', { name: /Choose where to save/i }));
      await waitFor(() => {
        const genBtn = screen.getByRole('button', { name: 'Generate recovery files' }) as HTMLButtonElement;
        expect(genBtn.disabled).toBe(false);
      });
      await fireEvent.click(screen.getByRole('button', { name: 'Generate recovery files' }));
      await waitFor(() => screen.getByTestId('print-recovery-sheet-btn'));

      // 1. Direct print renders strictly escaped text in .recovery-print-sheet (portaled to body) and clears on afterprint
      await fireEvent.click(screen.getByTestId('print-recovery-sheet-btn'));
      await waitFor(() => expect(printSpy).toHaveBeenCalledTimes(1));
      const printEl = screen.getByTestId('recovery-print-sheet');
      expect(printEl.parentElement).toBe(document.body);
      expect(printEl.textContent).toContain('<script>alert(1)</script>');
      expect(printEl.querySelector('script')).toBeNull();
      expect(document.body.classList.contains('printing-recovery-sheet')).toBe(true);

      window.dispatchEvent(new Event('afterprint'));
      await waitFor(() => expect(screen.queryByTestId('recovery-print-sheet')).toBeNull());
      expect(document.body.classList.contains('printing-recovery-sheet')).toBe(false);

      // 2. Local cleanup stays disabled until sheetConfirmed is checked, then removes BOTH .txt and .escrow
      const removeBtn = screen.getByTestId('remove-local-escrow-btn') as HTMLButtonElement;
      expect(removeBtn.disabled).toBe(true);
      await fireEvent.click(screen.getByLabelText(/I've printed the sheet/i));
      expect(removeBtn.disabled).toBe(false);

      await fireEvent.click(removeBtn);
      await waitFor(() => screen.getByTestId('escrow-removed-ok'));
      expect(mockInvoke).toHaveBeenCalledWith('backup_delete_escrow_artifact', {
        path: '/Users/doc/Desktop/ferriscribe-recovery-sheet.txt',
      });
      expect(mockInvoke).toHaveBeenCalledWith('backup_delete_escrow_artifact', {
        path: '/Users/doc/Desktop/ferriscribe-recovery-key.escrow',
      });
      expect(screen.getByTestId('escrow-removed-ok').textContent).toContain('iCloud Drive');
    } finally {
      printSpy.mockRestore();
    }
  });

  it('surfaces async window.print() rejection (macOS Tauri IPC) and clears print sheet on step navigation', async () => {
    // Tauri overrides `window.print` on macOS to return a Promise from `plugin:webview|print`.
    const printSpy = vi
      .spyOn(window, 'print')
      .mockImplementationOnce(() => Promise.reject(new Error('webview.print not allowed')) as unknown as void)
      .mockImplementationOnce(() => Promise.resolve() as unknown as void);
    try {
      mockOpen
        .mockResolvedValueOnce('/Volumes/ClinicUSB')
        .mockResolvedValueOnce('/Users/doc/Desktop');
      mockInvoke.mockImplementation((cmd: string) => {
        if (cmd === 'backup_status') return Promise.resolve(statusPayload({ wrappingKeyPresent: false }));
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
        if (cmd === 'backup_check_same_volume') {
          return Promise.resolve({ sameVolume: false, overlapsPath: false });
        }
        if (cmd === 'backup_escrow_init') {
          return Promise.resolve({
            sheetPath: '/Users/doc/Desktop/ferriscribe-recovery-sheet.txt',
            usbPath: '/Users/doc/Desktop/ferriscribe-recovery-key.escrow',
            recoveryDomain: 'a'.repeat(64),
          });
        }
        if (cmd === 'backup_escrow_verify') return Promise.resolve('verified');
        if (cmd === 'backup_escrow_print_content') {
          return Promise.resolve('FerriScribe Backup Recovery Sheet\nKEY-BLOCK');
        }
        return Promise.resolve({});
      });

      render(BackupWizard);
      await waitFor(() => screen.getByTestId('card-usb'));
      await fireEvent.click(screen.getByTestId('card-usb'));
      await waitFor(() => screen.getByTestId('folder-probe-ok'));
      await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));

      await fireEvent.click(screen.getByRole('button', { name: /Choose where to save/i }));
      await waitFor(() => {
        const genBtn = screen.getByRole('button', { name: 'Generate recovery files' }) as HTMLButtonElement;
        expect(genBtn.disabled).toBe(false);
      });
      await fireEvent.click(screen.getByRole('button', { name: 'Generate recovery files' }));
      await waitFor(() => screen.getByTestId('print-recovery-sheet-btn'));

      // 1. Rejected async window.print() surfaces print-error and cleans up DOM/body class
      await fireEvent.click(screen.getByTestId('print-recovery-sheet-btn'));
      await waitFor(() => expect(screen.getByTestId('print-error').textContent).toContain('webview.print not allowed'));
      expect(screen.queryByTestId('recovery-print-sheet')).toBeNull();
      expect(document.body.classList.contains('printing-recovery-sheet')).toBe(false);
      expect((screen.getByTestId('print-recovery-sheet-btn') as HTMLButtonElement).disabled).toBe(false);

      // 2. Subsequent async print mounts on document.body and clears immediately when leaving the step
      await fireEvent.click(screen.getByTestId('print-recovery-sheet-btn'));
      await waitFor(() => expect(printSpy).toHaveBeenCalledTimes(2));
      expect(screen.getByTestId('recovery-print-sheet').parentElement).toBe(document.body);
      expect(document.body.classList.contains('printing-recovery-sheet')).toBe(true);

      await fireEvent.click(screen.getByRole('button', { name: 'Back' }));
      await waitFor(() => expect(screen.queryByTestId('recovery-print-sheet')).toBeNull());
      expect(document.body.classList.contains('printing-recovery-sheet')).toBe(false);
    } finally {
      printSpy.mockRestore();
    }
  });

  it('resets printBusy when navigating off escrow mid-print so returning does not wedge printing (#21)', async () => {
    let resolvePrintContent!: (text: string) => void;
    const printSpy = vi.spyOn(window, 'print').mockImplementation(() => {});
    try {
      mockOpen
        .mockResolvedValueOnce('/Volumes/ClinicUSB')
        .mockResolvedValueOnce('/Users/doc/Desktop');
      let printFetchCount = 0;
      mockInvoke.mockImplementation((cmd: string) => {
        if (cmd === 'backup_status') return Promise.resolve(statusPayload({ wrappingKeyPresent: false }));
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
        if (cmd === 'backup_check_same_volume') {
          return Promise.resolve({ sameVolume: false, overlapsPath: false });
        }
        if (cmd === 'backup_escrow_init') {
          return Promise.resolve({
            sheetPath: '/Users/doc/Desktop/ferriscribe-recovery-sheet.txt',
            usbPath: '/Users/doc/Desktop/ferriscribe-recovery-key.escrow',
            recoveryDomain: 'a'.repeat(64),
          });
        }
        if (cmd === 'backup_escrow_verify') return Promise.resolve('verified');
        if (cmd === 'backup_escrow_print_content') {
          printFetchCount += 1;
          if (printFetchCount === 1) {
            return new Promise<string>((resolve) => {
              resolvePrintContent = resolve;
            });
          }
          return Promise.resolve('FerriScribe Backup Recovery Sheet\nSECOND');
        }
        return Promise.resolve({});
      });

      render(BackupWizard);
      await waitFor(() => screen.getByTestId('card-usb'));
      await fireEvent.click(screen.getByTestId('card-usb'));
      await waitFor(() => screen.getByTestId('folder-probe-ok'));
      await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));

      await fireEvent.click(screen.getByRole('button', { name: /Choose where to save/i }));
      await waitFor(() => {
        const genBtn = screen.getByRole('button', { name: 'Generate recovery files' }) as HTMLButtonElement;
        expect(genBtn.disabled).toBe(false);
      });
      await fireEvent.click(screen.getByRole('button', { name: 'Generate recovery files' }));
      await waitFor(() => screen.getByTestId('print-recovery-sheet-btn'));

      // Start printing while getEscrowPrintContent is still pending, then leave step.
      await fireEvent.click(screen.getByTestId('print-recovery-sheet-btn'));
      expect((screen.getByTestId('print-recovery-sheet-btn') as HTMLButtonElement).disabled).toBe(true);
      await fireEvent.click(screen.getByRole('button', { name: 'Back' }));

      // Stale print content resolves after leaving step.
      resolvePrintContent('STALE');
      await Promise.resolve();

      // Return to escrow step: print button must NOT be wedged disabled.
      await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
      const printBtn = (await screen.findByTestId('print-recovery-sheet-btn')) as HTMLButtonElement;
      expect(printBtn.disabled).toBe(false);
      await fireEvent.click(printBtn);
      await waitFor(() => expect(printSpy).toHaveBeenCalledTimes(1));
    } finally {
      printSpy.mockRestore();
    }
  });

  it('aborts runFirstBackup before runBackupNow and unregisters listener if unmounted while subscribing (#21)', async () => {
    let resolveListen!: (unlisten: () => void) => void;
    const unlistenSpy = vi.fn();
    mockListen.mockImplementationOnce(
      () => new Promise<() => void>((resolve) => { resolveListen = resolve; }),
    );
    mockOpen.mockResolvedValueOnce('/Volumes/ClinicUSB');
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') {
        return Promise.resolve(statusPayload({ wrappingKeyPresent: true, scheduleSupported: false }));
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
        return Promise.resolve({ backup_dest_path: '/Volumes/ClinicUSB' });
      }
      if (cmd === 'backup_run_now') {
        return Promise.resolve({ outcome: 'verified', statusWriteFailed: false });
      }
      return Promise.resolve({});
    });

    const view = render(BackupWizard);
    await waitFor(() => screen.getByTestId('card-usb'));
    await fireEvent.click(screen.getByTestId('card-usb'));
    await waitFor(() => screen.getByTestId('folder-probe-ok'));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    await waitFor(() => screen.getByLabelText(/I still have my printed recovery sheet/));
    await fireEvent.click(screen.getByLabelText(/I still have my printed recovery sheet/));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    await waitFor(() => screen.getByRole('button', { name: 'Continue' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    const runBtn = await screen.findByRole('button', { name: 'Back up now' });

    await fireEvent.click(runBtn);
    // Unmount BEFORE onBackupJobEvent resolves.
    view.unmount();
    resolveListen(unlistenSpy);
    await new Promise((r) => setTimeout(r, 0));

    expect(unlistenSpy).toHaveBeenCalledTimes(1);
    const cmds = mockInvoke.mock.calls.map((c) => c[0]);
    expect(cmds).not.toContain('backup_run_now');
  });

  it('detaches onBackupJobEvent listener immediately when unmounted mid-backup (#21)', async () => {
    const unlistenSpy = vi.fn();
    let resolveRun!: (res: unknown) => void;
    mockListen.mockResolvedValueOnce(unlistenSpy);
    mockOpen.mockResolvedValueOnce('/Volumes/ClinicUSB');
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'backup_status') {
        return Promise.resolve(statusPayload({ wrappingKeyPresent: true, scheduleSupported: false }));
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
        return Promise.resolve({ backup_dest_path: '/Volumes/ClinicUSB' });
      }
      if (cmd === 'backup_run_now') {
        return new Promise((resolve) => { resolveRun = resolve; });
      }
      return Promise.resolve({});
    });

    const view = render(BackupWizard);
    await waitFor(() => screen.getByTestId('card-usb'));
    await fireEvent.click(screen.getByTestId('card-usb'));
    await waitFor(() => screen.getByTestId('folder-probe-ok'));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    await waitFor(() => screen.getByLabelText(/I still have my printed recovery sheet/));
    await fireEvent.click(screen.getByLabelText(/I still have my printed recovery sheet/));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    await waitFor(() => screen.getByRole('button', { name: 'Continue' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    const runBtn = await screen.findByRole('button', { name: 'Back up now' });

    await fireEvent.click(runBtn);
    await waitFor(() =>
      expect(mockInvoke).toHaveBeenCalledWith('backup_run_now'),
    );

    // Unmount while backup_run_now is still running: unlisten must fire immediately.
    view.unmount();
    expect(unlistenSpy).toHaveBeenCalledTimes(1);

    // Settling backup_run_now later must not double-call unlisten.
    resolveRun({ outcome: 'verified', statusWriteFailed: false });
    await new Promise((r) => setTimeout(r, 0));
    expect(unlistenSpy).toHaveBeenCalledTimes(1);
  });
});
