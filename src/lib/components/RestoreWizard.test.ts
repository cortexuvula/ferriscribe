// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/svelte';
import RestoreWizard from './RestoreWizard.svelte';

const mockInvoke = vi.fn();
const mockListen = vi.fn();
const mockOpen = vi.fn();

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args),
}));
vi.mock('@tauri-apps/api/event', () => ({
  listen: (...args: unknown[]) => mockListen(...args),
}));
vi.mock('@tauri-apps/plugin-dialog', () => ({
  open: (...args: unknown[]) => mockOpen(...args),
}));

afterEach(() => {
  cleanup();
  mockInvoke.mockReset();
  mockListen.mockReset();
  mockOpen.mockReset();
});

function sampleInspection(overrides: Record<string, unknown> = {}) {
  return {
    sessionId: 'sess-opaque-1234',
    sourceKind: 'folderStore',
    snapshots: [
      {
        snapshotId: 'snap-2026-12-13',
        createdAt: '2026-12-13T10:00:00Z',
        recordingCount: 14,
        audioFileCount: 11,
        audioFreeCount: 3,
        totalBytes: 42_000_000,
        qualification: 'DEVICE',
      },
      {
        snapshotId: 'snap-2026-12-10',
        createdAt: '2026-12-10T10:00:00Z',
        recordingCount: 10,
        audioFileCount: 8,
        audioFreeCount: 2,
        totalBytes: 30_000_000,
        qualification: 'DEVICE',
      },
    ],
    liveDataState: 'empty',
    existingRecordingCount: 0,
    ...overrides,
  };
}

describe('RestoreWizard', () => {
  it('completes folder restore end-to-end using opaque sessionId (no key round-trip on Step 3) and disables controls while restoring', async () => {
    const listeners: {
      progress: ((e: { payload: { phase: string; message: string } }) => void) | null;
    } = { progress: null };
    mockListen.mockImplementation(async (eventName: string, cb: (e: unknown) => void) => {
      if (eventName === 'restore-progress') {
        listeners.progress = cb as typeof listeners.progress;
      }
      return () => {};
    });
    mockOpen.mockResolvedValueOnce('/Volumes/ClinicBackupUSB');

    let resolveExecute!: (val: unknown) => void;
    const pendingExecute = new Promise((resolve) => {
      resolveExecute = resolve;
    });

    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'backup_restore_inspect_folder') return sampleInspection();
      if (cmd === 'backup_restore_execute') return pendingExecute;
      if (cmd === 'restart_app_from_recovery') return undefined;
      return undefined;
    });

    render(RestoreWizard, { props: { mode: 'standalone' } });

    // Step 1: pick USB/folder
    await fireEvent.click(screen.getByTestId('restore-source-folder'));
    await waitFor(() => expect(screen.getByText('/Volumes/ClinicBackupUSB')).toBeTruthy());
    await fireEvent.click(screen.getByTestId('restore-source-continue'));

    // Step 2: type spaced key + optional check code
    await fireEvent.click(screen.getByTestId('unlock-tab-typed'));
    const keyInput = screen.getByLabelText(/64-character recovery key/i) as HTMLTextAreaElement;
    const checkInput = screen.getByLabelText(/Verification tag/i) as HTMLInputElement;
    const typedKey = 'a1b2 c3d4 '.repeat(8).trim();
    await fireEvent.input(keyInput, { target: { value: typedKey } });
    await fireEvent.input(checkInput, { target: { value: '1234abcd5678ef90' } });

    await fireEvent.click(screen.getByTestId('restore-inspect-btn'));
    await waitFor(() => expect(screen.getByTestId('restore-snapshot-select')).toBeTruthy());

    // Verify inspect received key, and Step 3 shows snapshot selector + counts
    expect(mockInvoke).toHaveBeenCalledWith('backup_restore_inspect_folder', {
      sourcePath: '/Volumes/ClinicBackupUSB',
      keyFilePath: null,
      keyHex: typedKey,
      checkCode: '1234abcd5678ef90',
    });
    expect(document.body.textContent).toContain('14');
    expect(document.body.textContent).toContain('11');

    // Start restore — verify opaque sessionId only (ZERO keyHex/token passed)
    await fireEvent.click(screen.getByTestId('restore-execute-btn'));
    expect(mockInvoke).toHaveBeenCalledWith('backup_restore_execute', {
      sessionId: 'sess-opaque-1234',
      snapshotId: 'snap-2026-12-13',
      confirmReplaceExisting: false,
    });

    // While restoring, Back and Cancel/Exit buttons must be disabled
    const backBtn = screen.getByTestId('restore-back-btn') as HTMLButtonElement;
    const cancelBtn = screen.getByTestId('restore-cancel-btn') as HTMLButtonElement;
    expect(backBtn.disabled).toBe(true);
    expect(cancelBtn.disabled).toBe(true);

    // Live progress event renders
    listeners.progress?.({ payload: { phase: 'restoring', message: 'Restoring notes…' } });
    await waitFor(() => expect(screen.getByTestId('restore-progress').textContent).toContain('Restoring notes…'));

    // Finish restore -> success screen -> Restart FerriScribe
    resolveExecute({
      snapshotId: 'snap-2026-12-13',
      filesRestored: 12,
      recordingFiles: 11,
      qualification: 'DEVICE',
    });
    await waitFor(() => expect(screen.getByTestId('restore-restart-btn')).toBeTruthy());
    await fireEvent.click(screen.getByTestId('restore-restart-btn'));
    expect(mockInvoke).toHaveBeenCalledWith('restart_app_from_recovery');
  });

  it('supports Backup Server HTTPS + custom CA PEM / trust export and rejects plain http://', async () => {
    mockListen.mockResolvedValue(() => {});
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'backup_restore_inspect_server') {
        return sampleInspection({ sourceKind: 'server', liveDataState: 'has_existing_data', existingRecordingCount: 5 });
      }
      if (cmd === 'backup_restore_cancel') return undefined;
      return undefined;
    });

    render(RestoreWizard, { props: { mode: 'standalone' } });
    await fireEvent.click(screen.getByTestId('restore-source-server'));

    // Rejects plain http:// before advancing
    await fireEvent.input(screen.getByLabelText(/Backup Server URL/i), {
      target: { value: 'http://insecure.clinic.local:8443' },
    });
    await fireEvent.input(screen.getByLabelText(/Access token/i), {
      target: { value: 'tok-secret-123' },
    });
    await fireEvent.click(screen.getByTestId('restore-source-continue'));
    expect(screen.getByRole('alert').textContent).toMatch(/https:\/\//i);

    // Valid HTTPS + custom CA PEM advances to Step 2
    await fireEvent.input(screen.getByLabelText(/Backup Server URL/i), {
      target: { value: 'https://backup.clinic.local:8443' },
    });
    const pem = '-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----';
    await fireEvent.input(screen.getByLabelText(/Clinic IT trust export/i), {
      target: { value: pem },
    });
    await fireEvent.click(screen.getByTestId('restore-source-continue'));

    // Pick key file in Step 2
    mockOpen.mockResolvedValueOnce('/Users/doc/backup-key.escrow');
    await fireEvent.click(screen.getByTestId('pick-key-file-btn'));
    await waitFor(() => expect(screen.getByText('/Users/doc/backup-key.escrow')).toBeTruthy());
    await fireEvent.click(screen.getByTestId('restore-inspect-btn'));

    await waitFor(() => expect(screen.getByTestId('restore-confirm-replace')).toBeTruthy());
    expect(mockInvoke).toHaveBeenCalledWith('backup_restore_inspect_server', {
      url: 'https://backup.clinic.local:8443',
      token: 'tok-secret-123',
      qualificationJson: null,
      caPem: pem,
      keyFilePath: '/Users/doc/backup-key.escrow',
      keyHex: null,
      checkCode: null,
    });

    // Execute button disabled until explicit replacement checkbox is checked
    const execBtn = screen.getByTestId('restore-execute-btn') as HTMLButtonElement;
    expect(execBtn.disabled).toBe(true);
    await fireEvent.click(screen.getByTestId('restore-confirm-replace'));
    expect(execBtn.disabled).toBe(false);

    // Cancel & return cancels session and calls restart_app_from_recovery
    await fireEvent.click(screen.getByTestId('restore-cancel-btn'));
    await waitFor(() => {
      expect(mockInvoke).toHaveBeenCalledWith('backup_restore_cancel', {
        sessionId: 'sess-opaque-1234',
      });
      expect(mockInvoke).toHaveBeenCalledWith('restart_app_from_recovery');
    });
  });

  it('handles backend CONFIRMATION_REQUIRED cleanly when live data changes after preview', async () => {
    mockListen.mockResolvedValue(() => {});
    mockOpen.mockResolvedValueOnce('/Volumes/BackupUSB');
    let attempts = 0;
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'backup_restore_inspect_folder') return sampleInspection({ liveDataState: 'empty' });
      if (cmd === 'backup_restore_execute') {
        attempts += 1;
        if (attempts === 1) {
          throw { kind: 'InvalidInput', message: 'CONFIRMATION_REQUIRED: existing data appeared' };
        }
        return { snapshotId: 'snap-2026-12-13', filesRestored: 3, recordingFiles: 2, qualification: 'DEVICE' };
      }
      return undefined;
    });

    render(RestoreWizard, { props: { mode: 'recovery', onBackToDialog: vi.fn() } });
    await fireEvent.click(screen.getByTestId('restore-source-folder'));
    await waitFor(() => expect(screen.getByText('/Volumes/BackupUSB')).toBeTruthy());
    await fireEvent.click(screen.getByTestId('restore-source-continue'));

    mockOpen.mockResolvedValueOnce('/Users/doc/key.escrow');
    await fireEvent.click(screen.getByTestId('pick-key-file-btn'));
    await waitFor(() => expect(screen.getByText('/Users/doc/key.escrow')).toBeTruthy());
    await fireEvent.click(screen.getByTestId('restore-inspect-btn'));
    await waitFor(() => expect(screen.getByTestId('restore-execute-btn')).toBeTruthy());

    await fireEvent.click(screen.getByTestId('restore-execute-btn'));
    await waitFor(() => expect(screen.getByTestId('restore-confirm-replace')).toBeTruthy());
    const replaceWarning = screen.getByTestId('restore-replace-warning');
    expect(replaceWarning.textContent).toMatch(/existing data or.*encryption key/i);
    expect(replaceWarning.textContent).not.toMatch(/unreadable database/i);
    expect((screen.getByTestId('restore-execute-btn') as HTMLButtonElement).disabled).toBe(true);

    await fireEvent.click(screen.getByTestId('restore-confirm-replace'));
    await fireEvent.click(screen.getByTestId('restore-execute-btn'));
    await waitFor(() => expect(screen.getByTestId('restore-restart-btn')).toBeTruthy());
    expect(screen.queryByTestId('restore-keystore-skipped-notice')).toBeNull();
    expect(screen.queryByTestId('restore-storage-path-reset-notice')).toBeNull();
  });

  it('shows non-blocking skipped-snapshots warning while allowing healthy restore and post-restore notices', async () => {
    mockListen.mockResolvedValue(() => {});
    mockOpen.mockResolvedValueOnce('/Volumes/BackupUSB');
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'backup_restore_inspect_folder') {
        return sampleInspection({
          liveDataState: 'empty',
          skippedSnapshots: [
            {
              snapshotId: 'snap-2026-12-12-wrongkey',
              createdAt: '2026-12-12T08:30:00Z',
              reason: 'Could not decrypt backup metadata with this recovery key',
            },
            {
              snapshotId: 'snap-2026-12-14-badreceipt',
              createdAt: null,
              reason: 'Backup receipt is malformed or tampered',
            },
          ],
        });
      }
      if (cmd === 'backup_restore_execute') {
        return {
          snapshotId: 'snap-2026-12-10',
          filesRestored: 10,
          recordingFiles: 8,
          qualification: 'DEVICE',
          keystoreSkipped: true,
          storagePathReset: true,
        };
      }
      return undefined;
    });

    render(RestoreWizard, { props: { mode: 'standalone' } });
    await fireEvent.click(screen.getByTestId('restore-source-folder'));
    await waitFor(() => expect(screen.getByText('/Volumes/BackupUSB')).toBeTruthy());
    await fireEvent.click(screen.getByTestId('restore-source-continue'));

    mockOpen.mockResolvedValueOnce('/Users/doc/key.escrow');
    await fireEvent.click(screen.getByTestId('pick-key-file-btn'));
    await waitFor(() => expect(screen.getByText('/Users/doc/key.escrow')).toBeTruthy());
    await fireEvent.click(screen.getByTestId('restore-inspect-btn'));

    // Warning banner lists both timestamped and null-timestamp skipped snapshots without blocking restore.
    const warnBox = await waitFor(() => screen.getByTestId('restore-skipped-snapshots-warning'));
    expect(warnBox.textContent).toContain('2 backup snapshots were skipped');
    expect(warnBox.textContent).toContain('snap-2026-12-12-wrongkey');
    expect(warnBox.textContent).toContain('Could not decrypt backup metadata');
    expect(warnBox.textContent).toContain('snap-2026-12-14-badreceipt');
    expect(warnBox.textContent).toContain('Backup receipt is malformed or tampered');

    // User can still pick any healthy snapshot and execute the restore.
    await fireEvent.change(screen.getByTestId('restore-snapshot-select'), {
      target: { value: 'snap-2026-12-10' },
    });
    const execBtn = screen.getByTestId('restore-execute-btn') as HTMLButtonElement;
    expect(execBtn.disabled).toBe(false);
    await fireEvent.click(execBtn);

    await waitFor(() => expect(screen.getByTestId('restore-complete')).toBeTruthy());
    expect(mockInvoke).toHaveBeenCalledWith('backup_restore_execute', {
      sessionId: 'sess-opaque-1234',
      snapshotId: 'snap-2026-12-10',
      confirmReplaceExisting: false,
    });

    // Post-restore notices render when keystoreSkipped and storagePathReset are true.
    const ksNotice = screen.getByTestId('restore-keystore-skipped-notice');
    expect(ksNotice.textContent).toMatch(/API keys/i);
    const spNotice = screen.getByTestId('restore-storage-path-reset-notice');
    expect(spNotice.textContent).toMatch(/default storage folder/i);
  });

  it('renders singular skippedSnapshots copy and handles duplicate "unknown" snapshotIds without duplicate-key errors', async () => {
    mockListen.mockResolvedValue(() => {});

    // Case 1: singular skipped snapshot (length === 1)
    mockOpen.mockResolvedValueOnce('/Volumes/BackupUSB');
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'backup_restore_inspect_folder') {
        return sampleInspection({
          liveDataState: 'empty',
          skippedSnapshots: [
            {
              snapshotId: 'snap-single-bad',
              createdAt: '2026-12-11T09:00:00Z',
              reason: 'Wrong recovery key',
            },
          ],
        });
      }
      return undefined;
    });

    render(RestoreWizard, { props: { mode: 'standalone' } });
    await fireEvent.click(screen.getByTestId('restore-source-folder'));
    await waitFor(() => expect(screen.getByText('/Volumes/BackupUSB')).toBeTruthy());
    await fireEvent.click(screen.getByTestId('restore-source-continue'));

    mockOpen.mockResolvedValueOnce('/Users/doc/key.escrow');
    await fireEvent.click(screen.getByTestId('pick-key-file-btn'));
    await waitFor(() => expect(screen.getByText('/Users/doc/key.escrow')).toBeTruthy());
    await fireEvent.click(screen.getByTestId('restore-inspect-btn'));

    const singleWarn = await waitFor(() => screen.getByTestId('restore-skipped-snapshots-warning'));
    expect(singleWarn.textContent).toContain('1 backup snapshot was skipped');
    expect(singleWarn.textContent).toContain('snap-single-bad');

    // Case 2: duplicate "unknown" snapshotIds render cleanly without Svelte each_key_duplicate error
    cleanup();
    mockInvoke.mockReset();
    mockOpen.mockReset();
    mockListen.mockResolvedValue(() => {});
    mockOpen.mockResolvedValueOnce('/Volumes/BackupUSB2');
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'backup_restore_inspect_folder') {
        return sampleInspection({
          liveDataState: 'locked_or_unreadable',
          skippedSnapshots: [
            { snapshotId: 'unknown', createdAt: null, reason: 'Unreadable metadata header A' },
            { snapshotId: 'unknown', createdAt: null, reason: 'Unreadable metadata header B' },
          ],
        });
      }
      return undefined;
    });

    render(RestoreWizard, { props: { mode: 'recovery', onBackToDialog: vi.fn() } });
    await fireEvent.click(screen.getByTestId('restore-source-folder'));
    await waitFor(() => expect(screen.getByText('/Volumes/BackupUSB2')).toBeTruthy());
    await fireEvent.click(screen.getByTestId('restore-source-continue'));

    mockOpen.mockResolvedValueOnce('/Users/doc/key2.escrow');
    await fireEvent.click(screen.getByTestId('pick-key-file-btn'));
    await waitFor(() => expect(screen.getByText('/Users/doc/key2.escrow')).toBeTruthy());
    await fireEvent.click(screen.getByTestId('restore-inspect-btn'));

    const dupWarn = await waitFor(() => screen.getByTestId('restore-skipped-snapshots-warning'));
    expect(dupWarn.textContent).toContain('2 backup snapshots were skipped');
    expect(dupWarn.textContent).toContain('Unreadable metadata header A');
    expect(dupWarn.textContent).toContain('Unreadable metadata header B');

    // Explicit locked_or_unreadable branch still shows the unreadable database copy
    const replaceWarn = screen.getByTestId('restore-replace-warning');
    expect(replaceWarn.textContent).toMatch(/Existing unreadable database on this computer/i);
  });

  it('toggles keystoreSkipped and storagePathReset post-restore notices independently', async () => {
    for (const { keystoreSkipped, storagePathReset } of [
      { keystoreSkipped: true, storagePathReset: false },
      { keystoreSkipped: false, storagePathReset: true },
    ]) {
      cleanup();
      mockInvoke.mockReset();
      mockOpen.mockReset();
      mockListen.mockResolvedValue(() => {});
      mockOpen.mockResolvedValueOnce('/Volumes/BackupUSB');
      mockInvoke.mockImplementation(async (cmd: string) => {
        if (cmd === 'backup_restore_inspect_folder') return sampleInspection({ liveDataState: 'empty' });
        if (cmd === 'backup_restore_execute') {
          return {
            snapshotId: 'snap-2026-12-13',
            filesRestored: 5,
            recordingFiles: 4,
            qualification: 'DEVICE',
            keystoreSkipped,
            storagePathReset,
          };
        }
        return undefined;
      });

      render(RestoreWizard, { props: { mode: 'standalone' } });
      await fireEvent.click(screen.getByTestId('restore-source-folder'));
      await waitFor(() => expect(screen.getByText('/Volumes/BackupUSB')).toBeTruthy());
      await fireEvent.click(screen.getByTestId('restore-source-continue'));

      mockOpen.mockResolvedValueOnce('/Users/doc/key.escrow');
      await fireEvent.click(screen.getByTestId('pick-key-file-btn'));
      await waitFor(() => expect(screen.getByText('/Users/doc/key.escrow')).toBeTruthy());
      await fireEvent.click(screen.getByTestId('restore-inspect-btn'));
      await waitFor(() => expect(screen.getByTestId('restore-execute-btn')).toBeTruthy());

      await fireEvent.click(screen.getByTestId('restore-execute-btn'));
      await waitFor(() => expect(screen.getByTestId('restore-complete')).toBeTruthy());

      if (keystoreSkipped) {
        expect(screen.getByTestId('restore-keystore-skipped-notice')).toBeTruthy();
      } else {
        expect(screen.queryByTestId('restore-keystore-skipped-notice')).toBeNull();
      }

      if (storagePathReset) {
        expect(screen.getByTestId('restore-storage-path-reset-notice')).toBeTruthy();
      } else {
        expect(screen.queryByTestId('restore-storage-path-reset-notice')).toBeNull();
      }
    }
  });

  it('routes server mode Back-from-Preview to Step 1 with a security notice when serverToken was cleared, then allows re-inspect', async () => {
    mockListen.mockResolvedValue(() => {});
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'backup_restore_inspect_server') {
        return sampleInspection({ sourceKind: 'server', liveDataState: 'empty' });
      }
      if (cmd === 'backup_restore_cancel') return undefined;
      return undefined;
    });

    render(RestoreWizard, { props: { mode: 'standalone' } });
    await fireEvent.click(screen.getByTestId('restore-source-server'));
    await fireEvent.input(screen.getByLabelText(/Backup Server URL/i), {
      target: { value: 'https://backup.clinic.local:8443' },
    });
    await fireEvent.input(screen.getByLabelText(/Access token/i), {
      target: { value: 'tok-first-secret' },
    });
    await fireEvent.click(screen.getByTestId('restore-source-continue'));

    mockOpen.mockResolvedValueOnce('/Users/doc/backup-key.escrow');
    await fireEvent.click(screen.getByTestId('pick-key-file-btn'));
    await waitFor(() => expect(screen.getByText('/Users/doc/backup-key.escrow')).toBeTruthy());
    await fireEvent.click(screen.getByTestId('restore-inspect-btn'));
    await waitFor(() => expect(screen.getByTestId('restore-back-btn')).toBeTruthy());

    // Going Back from Preview in server mode returns to Step 1 (source) because token was cleared
    await fireEvent.click(screen.getByTestId('restore-back-btn'));
    const notice = await waitFor(() => screen.getByTestId('restore-source-notice'));
    expect(notice.getAttribute('role')).toBe('status');
    expect(notice.textContent).toMatch(/access token was cleared/i);

    const urlInput = screen.getByLabelText(/Backup Server URL/i) as HTMLInputElement;
    const tokenInput = screen.getByLabelText(/Access token/i) as HTMLInputElement;
    expect(urlInput.value).toBe('https://backup.clinic.local:8443');
    expect(tokenInput.value).toBe('');

    // Re-enter token, continue to Step 2, and re-inspect successfully with the new token
    await fireEvent.input(tokenInput, { target: { value: 'tok-second-secret' } });
    expect(screen.queryByTestId('restore-source-notice')).toBeNull();
    await fireEvent.click(screen.getByTestId('restore-source-continue'));
    await waitFor(() => expect(screen.getByTestId('restore-inspect-btn')).toBeTruthy());
    await fireEvent.click(screen.getByTestId('restore-inspect-btn'));
    await waitFor(() => expect(screen.getByTestId('restore-execute-btn')).toBeTruthy());

    expect(mockInvoke).toHaveBeenLastCalledWith('backup_restore_inspect_server', {
      url: 'https://backup.clinic.local:8443',
      token: 'tok-second-secret',
      qualificationJson: null,
      caPem: null,
      keyFilePath: '/Users/doc/backup-key.escrow',
      keyHex: null,
      checkCode: null,
    });
  });

  it('shows restartError when Cancel fails in standalone mode on Steps 1 and 3', async () => {
    mockListen.mockResolvedValue(() => {});
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'restart_app_from_recovery') {
        throw new Error('Restart IPC unavailable');
      }
      if (cmd === 'backup_restore_inspect_folder') {
        return sampleInspection({ liveDataState: 'empty' });
      }
      if (cmd === 'backup_restore_cancel') return undefined;
      return undefined;
    });

    // Step 1 Cancel failure
    render(RestoreWizard, { props: { mode: 'standalone' } });
    await fireEvent.click(screen.getByTestId('restore-cancel-btn'));
    const step1Err = await waitFor(() => screen.getByTestId('restore-restart-error'));
    expect(step1Err.textContent).toContain('Restart IPC unavailable');

    // Proceed to Step 3 and trigger Cancel failure there too
    mockOpen.mockResolvedValueOnce('/Volumes/BackupUSB');
    await fireEvent.click(screen.getByTestId('restore-source-folder'));
    await waitFor(() => expect(screen.getByText('/Volumes/BackupUSB')).toBeTruthy());
    expect(screen.queryByTestId('restore-restart-error')).toBeNull();
    await fireEvent.click(screen.getByTestId('restore-source-continue'));

    mockOpen.mockResolvedValueOnce('/Users/doc/key.escrow');
    await fireEvent.click(screen.getByTestId('pick-key-file-btn'));
    await waitFor(() => expect(screen.getByText('/Users/doc/key.escrow')).toBeTruthy());
    await fireEvent.click(screen.getByTestId('restore-inspect-btn'));
    await waitFor(() => expect(screen.getByTestId('restore-cancel-btn')).toBeTruthy());

    await fireEvent.click(screen.getByTestId('restore-cancel-btn'));
    const step3Err = await waitFor(() => screen.getByTestId('restore-restart-error'));
    expect(step3Err.textContent).toContain('Restart IPC unavailable');
  });

  it('clears stale inspectError after Back (Step 2 -> Step 1) and Continue', async () => {
    mockListen.mockResolvedValue(() => {});
    mockOpen.mockResolvedValueOnce('/Volumes/WrongBackupUSB');
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'backup_restore_inspect_folder') {
        throw new Error('Recovery key did not match this backup');
      }
      return undefined;
    });

    render(RestoreWizard, { props: { mode: 'standalone' } });
    await fireEvent.click(screen.getByTestId('restore-source-folder'));
    await waitFor(() => expect(screen.getByText('/Volumes/WrongBackupUSB')).toBeTruthy());
    await fireEvent.click(screen.getByTestId('restore-source-continue'));

    mockOpen.mockResolvedValueOnce('/Users/doc/key.escrow');
    await fireEvent.click(screen.getByTestId('pick-key-file-btn'));
    await waitFor(() => expect(screen.getByText('/Users/doc/key.escrow')).toBeTruthy());
    await fireEvent.click(screen.getByTestId('restore-inspect-btn'));

    const err = await waitFor(() => screen.getByTestId('restore-inspect-error'));
    expect(err.textContent).toContain('Recovery key did not match this backup');

    // Back to Step 1 -> pick another folder -> Continue -> stale inspectError must be gone
    await fireEvent.click(screen.getByTestId('unlock-back-btn'));
    mockOpen.mockResolvedValueOnce('/Volumes/RightBackupUSB');
    await fireEvent.click(screen.getByTestId('restore-source-folder'));
    await waitFor(() => expect(screen.getByText('/Volumes/RightBackupUSB')).toBeTruthy());
    await fireEvent.click(screen.getByTestId('restore-source-continue'));

    await waitFor(() => expect(screen.getByTestId('restore-inspect-btn')).toBeTruthy());
    expect(screen.queryByTestId('restore-inspect-error')).toBeNull();
  });
});
