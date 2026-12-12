// @vitest-environment jsdom
import { render, screen, fireEvent, waitFor, cleanup } from '@testing-library/svelte';
import { beforeEach, afterEach, describe, expect, it, vi } from 'vitest';
import GeneralBasics from './GeneralBasics.svelte';
import { settings } from '../../../stores/settings.svelte';
import { theme } from '../../../stores/theme.svelte';
import { confirmDialog } from '../../../stores/confirm.svelte';
import { getSettings, saveSettings } from '../../../api/settings';

vi.mock('../../../stores/confirm.svelte', () => ({
  confirmDialog: vi.fn(),
}));

vi.mock('../../../api/settings', async (original) => ({
  ...await original<typeof import('../../../api/settings')>(),
  getSettings: vi.fn(),
  saveSettings: vi.fn(),
}));

const initial = JSON.parse(JSON.stringify(settings.state));

beforeEach(async () => {
  vi.clearAllMocks();
  vi.mocked(getSettings).mockResolvedValue({ ...initial, theme: 'system' });
  vi.mocked(saveSettings).mockResolvedValue(undefined);
  await settings.load();
  theme.set('system');
});

afterEach(cleanup);

describe('GeneralBasics theme segmented radiogroup', () => {
  it('renders an accessible 3-option radiogroup with System selected by default', () => {
    render(GeneralBasics);
    const group = screen.getByRole('radiogroup', { name: 'Theme' });
    expect(group).toBeTruthy();

    const systemRadio = screen.getByRole('radio', { name: /System/ });
    const lightRadio = screen.getByRole('radio', { name: /Light/ });
    const darkRadio = screen.getByRole('radio', { name: /Dark/ });

    expect(systemRadio.getAttribute('aria-checked')).toBe('true');
    expect(systemRadio.getAttribute('tabindex')).toBe('0');
    expect(lightRadio.getAttribute('aria-checked')).toBe('false');
    expect(lightRadio.getAttribute('tabindex')).toBe('-1');
    expect(darkRadio.getAttribute('aria-checked')).toBe('false');
    expect(darkRadio.getAttribute('tabindex')).toBe('-1');
  });

  it('switches theme immediately on click and persists via settings.updateField', async () => {
    render(GeneralBasics);
    const darkRadio = screen.getByRole('radio', { name: /Dark/ });
    await fireEvent.click(darkRadio);

    expect(theme.preference).toBe('dark');
    expect(theme.resolved).toBe('dark');
    expect(darkRadio.getAttribute('aria-checked')).toBe('true');
    await waitFor(() => expect(saveSettings).toHaveBeenCalledTimes(1));
  });

  it('supports keyboard arrow, Home, and End navigation across options', async () => {
    render(GeneralBasics);
    const systemRadio = screen.getByRole('radio', { name: /System/ });
    const lightRadio = screen.getByRole('radio', { name: /Light/ });
    const darkRadio = screen.getByRole('radio', { name: /Dark/ });

    systemRadio.focus();
    await fireEvent.keyDown(systemRadio, { key: 'ArrowRight' });
    expect(lightRadio.getAttribute('aria-checked')).toBe('true');
    expect(document.activeElement).toBe(lightRadio);
    expect(theme.preference).toBe('light');

    await fireEvent.keyDown(lightRadio, { key: 'End' });
    expect(darkRadio.getAttribute('aria-checked')).toBe('true');
    expect(document.activeElement).toBe(darkRadio);
    expect(theme.preference).toBe('dark');

    await fireEvent.keyDown(darkRadio, { key: 'Home' });
    expect(systemRadio.getAttribute('aria-checked')).toBe('true');
    expect(document.activeElement).toBe(systemRadio);
    expect(theme.preference).toBe('system');

    await fireEvent.keyDown(systemRadio, { key: 'ArrowLeft' });
    expect(darkRadio.getAttribute('aria-checked')).toBe('true');
    expect(document.activeElement).toBe(darkRadio);
  });

  it('reverts theme store if persisting the selection fails', async () => {
    vi.mocked(getSettings).mockResolvedValue({ ...initial, theme: 'light' });
    await settings.load();
    theme.set('light');
    vi.mocked(saveSettings).mockRejectedValueOnce(new Error('disk full'));

    render(GeneralBasics);
    await fireEvent.click(screen.getByRole('radio', { name: /Dark/ }));

    await waitFor(() => expect(theme.preference).toBe('light'));
    expect(screen.getByRole('radio', { name: /Light/ }).getAttribute('aria-checked')).toBe('true');
  });
});

describe('GeneralBasics setup wizard relaunch', () => {
  it('does not reset onboarding_completed when the confirmation dialog is cancelled', async () => {
    vi.mocked(getSettings).mockResolvedValue({ ...initial, onboarding_completed: true });
    await settings.load();
    vi.mocked(confirmDialog).mockResolvedValueOnce(false);

    render(GeneralBasics);
    await fireEvent.click(screen.getByRole('button', { name: /Run setup wizard again/i }));

    await waitFor(() => expect(confirmDialog).toHaveBeenCalledTimes(1));
    expect(saveSettings).not.toHaveBeenCalled();
    expect(settings.state.onboarding_completed).toBe(true);
  });

  it('persists onboarding_completed = false when confirmed', async () => {
    vi.mocked(getSettings).mockResolvedValue({ ...initial, onboarding_completed: true });
    await settings.load();
    vi.mocked(confirmDialog).mockResolvedValueOnce(true);

    render(GeneralBasics);
    await fireEvent.click(screen.getByRole('button', { name: /Run setup wizard again/i }));

    await waitFor(() => expect(saveSettings).toHaveBeenCalledTimes(1));
    expect(saveSettings).toHaveBeenLastCalledWith(
      expect.objectContaining({ onboarding_completed: false }),
    );
  });

  it('shows an inline alert if resetting onboarding_completed fails', async () => {
    vi.mocked(getSettings).mockResolvedValue({ ...initial, onboarding_completed: true });
    await settings.load();
    vi.mocked(confirmDialog).mockResolvedValueOnce(true);
    vi.mocked(saveSettings).mockRejectedValueOnce(new Error('db readonly'));

    render(GeneralBasics);
    await fireEvent.click(screen.getByRole('button', { name: /Run setup wizard again/i }));

    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('db readonly');
  });
});
