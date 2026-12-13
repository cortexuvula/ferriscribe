// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { settingsNav } from '../../stores/settingsNav.svelte';
import { readBackupNudgeSnooze, clearBackupNudgeSnooze } from '../../utils/backupNudge';

const mockCountRecordings = vi.fn();
vi.mock('../../api/recordings', () => ({
  countRecordings: (...args: unknown[]) => mockCountRecordings(...(args as [])),
}));

import StepBackup from './StepBackup.svelte';

describe('StepBackup.svelte (Wave 1 lightweight 1-screen choice)', () => {
  beforeEach(() => {
    localStorage.clear();
    clearBackupNudgeSnooze();
    settingsNav.clear();
    mockCountRecordings.mockReset();
    mockCountRecordings.mockResolvedValue(4);
  });

  afterEach(() => cleanup());

  it('navigates to Backup Settings ONLY when onFinish commits true, and does NOT navigate when save fails', async () => {
    const failingFinish = vi.fn(async () => false);
    const onBack = vi.fn();

    render(StepBackup, {
      onFinish: failingFinish,
      onBack,
      finishing: false,
      finishError: null,
    });

    await fireEvent.click(screen.getByRole('button', { name: /Set up backup after onboarding/i }));
    await waitFor(() => expect(failingFinish).toHaveBeenCalledTimes(1));
    expect(settingsNav.state.requestedSection).toBeNull();

    cleanup();
    const okFinish = vi.fn(async () => true);
    render(StepBackup, {
      onFinish: okFinish,
      onBack,
      finishing: false,
      finishError: null,
    });

    await fireEvent.click(screen.getByRole('button', { name: /Set up backup after onboarding/i }));
    await waitFor(() => expect(okFinish).toHaveBeenCalledTimes(1));
    expect(settingsNav.state.requestedSection).toBe('backup');
    expect(readBackupNudgeSnooze()).toBeNull();
  });

  it('Remind me later snoozes using the authoritative recording count (never permanent dismiss)', async () => {
    mockCountRecordings.mockResolvedValue(7);
    const okFinish = vi.fn(async () => true);

    render(StepBackup, {
      onFinish: okFinish,
      onBack: vi.fn(),
      finishing: false,
      finishError: null,
    });

    await fireEvent.click(screen.getByRole('button', { name: /Remind me later/i }));
    await waitFor(() => expect(okFinish).toHaveBeenCalledTimes(1));
    expect(localStorage.getItem('ferriscribe-backup-nudge-dismissed')).toBeNull();
    const snooze = readBackupNudgeSnooze();
    expect(snooze).not.toBeNull();
    expect(snooze?.source).toBe('onboarding');
    expect(snooze?.recordingCountAtSnooze).toBe(7);
    expect(snooze?.days).toBe(7);
  });

  it('pairedClient mode explains inference-only pairing without claiming verified host backup coverage', () => {
    render(StepBackup, {
      onFinish: vi.fn(async () => true),
      onBack: vi.fn(),
      finishing: false,
      finishError: null,
      pairedClient: true,
    });

    const note = screen.getByTestId('paired-backup-note');
    expect(note.textContent).toContain('shares AI and transcription');
    expect(note.textContent).toContain('does not automatically guarantee');
    expect(screen.getByRole('button', { name: /Set up backup after onboarding/i })).toBeTruthy();
    expect(screen.getByRole('button', { name: /Remind me later/i })).toBeTruthy();
  });

  it('renders finishError with role=alert and disables controls while finishing', () => {
    render(StepBackup, {
      onFinish: vi.fn(async () => false),
      onBack: vi.fn(),
      finishing: true,
      finishError: 'Disk full while saving settings',
    });

    const alert = screen.getByRole('alert');
    expect(alert.textContent).toContain('Disk full while saving settings');
    expect((screen.getByRole('button', { name: /Back/i }) as HTMLButtonElement).disabled).toBe(true);
    const finishingBtns = screen.getAllByRole('button', { name: /Finishing/i });
    expect(finishingBtns.length).toBe(2);
    for (const btn of finishingBtns) {
      expect((btn as HTMLButtonElement).disabled).toBe(true);
    }
  });
});
