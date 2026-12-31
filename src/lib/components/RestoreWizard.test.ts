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
    await fireEvent.click(screen.getByTestId('restore-inspect-btn'));
    await waitFor(() => expect(screen.getByTestId('restore-execute-btn')).toBeTruthy());

    await fireEvent.click(screen.getByTestId('restore-execute-btn'));
    await waitFor(() => expect(screen.getByTestId('restore-confirm-replace')).toBeTruthy());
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
});
