// @vitest-environment jsdom
import { render, screen, fireEvent, waitFor, cleanup } from '@testing-library/svelte';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

const mockGetSettings = vi.fn();
const mockSaveSettings = vi.fn();
vi.mock('../../api/settings', async (original) => ({
  ...(await original<typeof import('../../api/settings')>()),
  getSettings: (...args: unknown[]) => mockGetSettings(...args),
  saveSettings: (...args: unknown[]) => mockSaveSettings(...args),
}));

const mockStartAutoCheck = vi.fn();
const mockStopAutoCheck = vi.fn();
vi.mock('../../stores/updater.svelte', () => ({
  updater: {
    startAutoCheck: (...args: unknown[]) => mockStartAutoCheck(...args),
    stopAutoCheck: (...args: unknown[]) => mockStopAutoCheck(...args),
  },
}));

import StepUpdates from './StepUpdates.svelte';
import { settings } from '../../stores/settings.svelte';

const baseConfig = JSON.parse(JSON.stringify(settings.state));

beforeEach(async () => {
  vi.clearAllMocks();
  mockGetSettings.mockResolvedValue({ ...baseConfig, auto_update_check: true });
  mockSaveSettings.mockResolvedValue(undefined);
  await settings.load();
});

afterEach(cleanup);

describe('StepUpdates', () => {
  it('renders an accessible radiogroup with accurate Settings navigation copy', () => {
    render(StepUpdates, { props: { onNext: vi.fn(), onBack: vi.fn(), onSkip: vi.fn() } });

    const group = screen.getByRole('radiogroup', { name: /Automatic updates/i });
    expect(group).toBeTruthy();

    const autoRadio = screen.getByRole('radio', { name: /Check automatically/i });
    const manualRadio = screen.getByRole('radio', { name: /I'll check manually/i });
    expect(autoRadio.getAttribute('aria-checked')).toBe('true');
    expect(manualRadio.getAttribute('aria-checked')).toBe('false');
    expect(manualRadio.textContent).toContain('Settings → About & Updates → Check for updates now');
  });

  it('saves auto_update_check=true and starts auto-check on Next when automatic is selected', async () => {
    const onNext = vi.fn();
    render(StepUpdates, { props: { onNext, onBack: vi.fn(), onSkip: vi.fn() } });

    await fireEvent.click(screen.getByRole('button', { name: /Next/i }));

    await waitFor(() => expect(onNext).toHaveBeenCalledTimes(1));
    expect(mockSaveSettings).toHaveBeenCalledWith(expect.objectContaining({ auto_update_check: true }));
    expect(mockStartAutoCheck).toHaveBeenCalledTimes(1);
    expect(mockStopAutoCheck).not.toHaveBeenCalled();
  });

  it('saves auto_update_check=false and stops auto-check when manual is selected', async () => {
    const onNext = vi.fn();
    render(StepUpdates, { props: { onNext, onBack: vi.fn(), onSkip: vi.fn() } });

    await fireEvent.click(screen.getByRole('radio', { name: /I'll check manually/i }));
    await fireEvent.click(screen.getByRole('button', { name: /Next/i }));

    await waitFor(() => expect(onNext).toHaveBeenCalledTimes(1));
    expect(mockSaveSettings).toHaveBeenCalledWith(expect.objectContaining({ auto_update_check: false }));
    expect(mockStopAutoCheck).toHaveBeenCalledTimes(1);
    expect(mockStartAutoCheck).not.toHaveBeenCalled();
  });

  it('Skip saves auto_update_check=false (never opts into phone-home) and stops auto-check', async () => {
    const onSkip = vi.fn();
    render(StepUpdates, { props: { onNext: vi.fn(), onBack: vi.fn(), onSkip } });

    await fireEvent.click(screen.getByRole('button', { name: /Skip for now/i }));

    await waitFor(() => expect(onSkip).toHaveBeenCalledTimes(1));
    expect(mockSaveSettings).toHaveBeenCalledWith(expect.objectContaining({ auto_update_check: false }));
    expect(mockStopAutoCheck).toHaveBeenCalledTimes(1);
    expect(mockStartAutoCheck).not.toHaveBeenCalled();
  });

  it('prevents double-click races while saving and displays an alert on save error', async () => {
    let rejectSave!: (err: Error) => void;
    mockSaveSettings.mockReturnValueOnce(
      new Promise<void>((_resolve, reject) => {
        rejectSave = reject;
      }),
    );

    const onNext = vi.fn();
    render(StepUpdates, { props: { onNext, onBack: vi.fn(), onSkip: vi.fn() } });

    const nextBtn = screen.getByRole('button', { name: /Next/i }) as HTMLButtonElement;
    await fireEvent.click(nextBtn);
    await fireEvent.click(nextBtn);

    expect(nextBtn.disabled).toBe(true);
    expect(mockSaveSettings).toHaveBeenCalledTimes(1);

    rejectSave(new Error('permission denied'));
    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('permission denied');
    expect(onNext).not.toHaveBeenCalled();
    expect(nextBtn.disabled).toBe(false);
  });

  it('invokes onBack when Back is clicked', async () => {
    const onBack = vi.fn();
    render(StepUpdates, { props: { onNext: vi.fn(), onBack, onSkip: vi.fn() } });
    await fireEvent.click(screen.getByRole('button', { name: /Back/i }));
    expect(onBack).toHaveBeenCalledTimes(1);
  });
});
