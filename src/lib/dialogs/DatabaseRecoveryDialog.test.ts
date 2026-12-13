// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen } from '@testing-library/svelte';
import DatabaseRecoveryDialog from './DatabaseRecoveryDialog.svelte';

const mockInvoke = vi.fn();
const mockOpen = vi.fn();

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => mockInvoke(...(args as [])),
}));
vi.mock('@tauri-apps/plugin-dialog', () => ({
  open: (...args: unknown[]) => mockOpen(...(args as [])),
}));

afterEach(() => {
  cleanup();
  mockInvoke.mockReset();
  mockOpen.mockReset();
});

describe('DatabaseRecoveryDialog', () => {
  it('already_held hides destructive wipe and legacy import, offering Try again & Quit', async () => {
    mockInvoke.mockResolvedValue(undefined);
    render(DatabaseRecoveryDialog, {
      props: { kind: 'already_held', reason: 'locked by primary' },
    });

    expect(screen.getByText(/already open or busy/i)).toBeTruthy();
    expect(screen.queryByText(/wipe and start fresh/i)).toBeNull();
    expect(screen.queryByText(/import unencrypted/i)).toBeNull();
    expect(screen.queryByTestId('recovery-restore-btn')).toBeNull();

    await fireEvent.click(screen.getByRole('button', { name: /try again/i }));
    expect(mockInvoke).toHaveBeenCalledWith('restart_app_from_recovery');

    mockInvoke.mockClear();
    cleanup();
    render(DatabaseRecoveryDialog, {
      props: { kind: 'already_held', reason: 'locked by primary' },
    });
    await fireEvent.click(screen.getByRole('button', { name: /quit/i }));
    expect(mockInvoke).toHaveBeenCalledWith('quit_app_from_recovery');
  });

  it('encryption_unavailable guides keychain unlock and tucks wipe under advanced disclosure', () => {
    render(DatabaseRecoveryDialog, {
      props: { kind: 'encryption_unavailable', reason: 'keychain locked' },
    });
    expect(screen.getByText(/keychain is locked or unavailable/i)).toBeTruthy();
    expect(screen.getByText(/advanced recovery options/i)).toBeTruthy();
  });

  it('missing_key invokes restart_app_from_recovery after wipe and formats structured AppError cleanly (no [object Object])', async () => {
    mockInvoke.mockRejectedValueOnce({ kind: 'Database', message: 'Keychain busy right now' });
    render(DatabaseRecoveryDialog, {
      props: { kind: 'missing_key', reason: 'no keychain entry' },
    });

    await fireEvent.click(screen.getByText(/wipe and start fresh/i));
    const input = screen.getByRole('textbox');
    await fireEvent.input(input, { target: { value: 'DELETE' } });
    await fireEvent.click(screen.getByRole('button', { name: /wipe and start fresh/i }));

    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('Keychain busy right now');
    expect(alert.textContent).not.toContain('[object Object]');

    // On success, invokes restart_app_from_recovery (never window.location.reload).
    mockInvoke.mockResolvedValue(undefined);
    await fireEvent.click(screen.getByRole('button', { name: /wipe and start fresh/i }));
    expect(mockInvoke).toHaveBeenCalledWith('recover_database_wipe');
    expect(mockInvoke).toHaveBeenCalledWith('restart_app_from_recovery');
  });

  it('missing_key and encryption_unavailable launch RestoreWizard in-place', async () => {
    render(DatabaseRecoveryDialog, {
      props: { kind: 'missing_key', reason: 'key missing' },
    });
    await fireEvent.click(screen.getByTestId('recovery-restore-btn'));
    expect(screen.getByTestId('restore-source-folder')).toBeTruthy();

    cleanup();
    render(DatabaseRecoveryDialog, {
      props: { kind: 'encryption_unavailable', reason: 'keychain locked' },
    });
    await fireEvent.click(screen.getByTestId('recovery-restore-btn'));
    expect(screen.getByTestId('restore-source-folder')).toBeTruthy();
  });
});
