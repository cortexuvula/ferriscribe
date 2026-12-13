// @vitest-environment jsdom
import { render, screen, fireEvent, waitFor, cleanup } from '@testing-library/svelte';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

const mockGetSettings = vi.fn();
const mockSaveSettings = vi.fn();
const mockConfirmDialog = vi.fn();
const mockEnterRestoreMode = vi.fn();
vi.mock('../../api/settings', async (original) => ({
  ...(await original<typeof import('../../api/settings')>()),
  getSettings: (...args: unknown[]) => mockGetSettings(...args),
  saveSettings: (...args: unknown[]) => mockSaveSettings(...args),
}));
vi.mock('../../stores/confirm.svelte', () => ({
  confirmDialog: (...args: unknown[]) => mockConfirmDialog(...args),
}));
vi.mock('../../api/restore', () => ({
  enterRestoreMode: (...args: unknown[]) => mockEnterRestoreMode(...args),
}));

import StepWelcome from './StepWelcome.svelte';
import { settings } from '../../stores/settings.svelte';
import { theme } from '../../stores/theme.svelte';

const baseConfig = JSON.parse(JSON.stringify(settings.state));

beforeEach(async () => {
  vi.clearAllMocks();
  mockGetSettings.mockResolvedValue({ ...baseConfig, theme: 'system' });
  mockSaveSettings.mockResolvedValue(undefined);
  await settings.load();
  theme.set('system');
});

afterEach(cleanup);

describe('StepWelcome', () => {
  it('renders standalone and Office Server copy and advances on continue', async () => {
    const onContinue = vi.fn();
    render(StepWelcome, { props: { onContinue } });

    expect(screen.getByRole('heading', { name: /Welcome to FerriScribe/i })).toBeTruthy();
    expect(document.body.textContent).toContain('Office Server');

    await fireEvent.click(screen.getByRole('button', { name: /Let's get started/i }));
    expect(onContinue).toHaveBeenCalledTimes(1);
  });

  it('switches theme via the accessible radiogroup and persists to settings', async () => {
    render(StepWelcome, { props: { onContinue: vi.fn() } });

    const group = screen.getByRole('radiogroup', { name: /Appearance/i });
    expect(group).toBeTruthy();

    const darkRadio = screen.getByRole('radio', { name: 'Dark' });
    await fireEvent.click(darkRadio);

    expect(theme.preference).toBe('dark');
    expect(darkRadio.getAttribute('aria-checked')).toBe('true');
    await waitFor(() => expect(mockSaveSettings).toHaveBeenCalledTimes(1));
    expect(mockSaveSettings).toHaveBeenLastCalledWith(expect.objectContaining({ theme: 'dark' }));
  });

  it('offers Restore from a backup, confirms, invokes enterRestoreMode, and formats errors', async () => {
    mockConfirmDialog.mockResolvedValueOnce(true);
    mockEnterRestoreMode.mockRejectedValueOnce({ kind: 'InvalidInput', message: 'Stop recording first.' });
    render(StepWelcome, { props: { onContinue: vi.fn() } });

    await fireEvent.click(screen.getByTestId('welcome-restore-btn'));
    expect(mockConfirmDialog).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(mockEnterRestoreMode).toHaveBeenCalledTimes(1));
    expect((await screen.findByRole('alert')).textContent).toContain('Stop recording first.');
  });
});
