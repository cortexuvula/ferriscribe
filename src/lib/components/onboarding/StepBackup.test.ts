// @vitest-environment jsdom
import { cleanup, render, screen, fireEvent, waitFor } from '@testing-library/svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

let capturedBackupDone: (() => void) | undefined;
let capturedDoneDisabled: boolean | undefined;

vi.mock('../settings/BackupWizard.svelte', async () => {
  return {
    default: vi.fn((_anchor: unknown, props: { onDone?: () => void; doneDisabled?: boolean }) => {
      capturedBackupDone = props.onDone;
      capturedDoneDisabled = props.doneDisabled;
    }),
  };
});

import StepBackup from './StepBackup.svelte';

describe('StepBackup.svelte', () => {
  beforeEach(() => {
    localStorage.clear();
    capturedBackupDone = undefined;
    capturedDoneDisabled = undefined;
  });

  afterEach(() => cleanup());

  it('completes without setting backup nudge dismissed when BackupWizard finishes, and sets it on Skip', async () => {
    const onFinish = vi.fn(async () => {});
    const onBack = vi.fn();

    render(StepBackup, {
      onFinish,
      onBack,
      finishing: false,
      finishError: null,
    });

    expect(screen.getByRole('heading', { level: 2 }).textContent).toContain('protect your data');

    // Completing BackupWizard calls onFinish without marking nudge dismissed.
    expect(capturedBackupDone).toBeTypeOf('function');
    capturedBackupDone?.();
    await waitFor(() => expect(onFinish).toHaveBeenCalledTimes(1));
    expect(localStorage.getItem('ferriscribe-backup-nudge-dismissed')).toBeNull();

    // Skipping sets the nudge-dismissed flag and calls onFinish.
    await fireEvent.click(screen.getByRole('button', { name: /Skip for now/i }));
    await waitFor(() => expect(onFinish).toHaveBeenCalledTimes(2));
    expect(localStorage.getItem('ferriscribe-backup-nudge-dismissed')).toBe('1');

    await fireEvent.click(screen.getByRole('button', { name: /Back/i }));
    expect(onBack).toHaveBeenCalledOnce();
  });

  it('renders finishError with role=alert and disables controls while finishing', () => {
    render(StepBackup, {
      onFinish: vi.fn(async () => {}),
      onBack: vi.fn(),
      finishing: true,
      finishError: 'Disk full while saving settings',
    });

    const alert = screen.getByRole('alert');
    expect(alert.textContent).toContain('Disk full while saving settings');
    expect((screen.getByRole('button', { name: /Back/i }) as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByRole('button', { name: /Finishing/i }) as HTMLButtonElement).disabled).toBe(true);
    expect(capturedDoneDisabled).toBe(true);
  });
});
