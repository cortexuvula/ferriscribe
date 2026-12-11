// @vitest-environment jsdom
/**
 * Sidebar — dynamic theme button label/aria-label, safe persistence error handling,
 * and active Settings footer state.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup } from '@testing-library/svelte';
import { flushSync } from 'svelte';

const updateFieldMock = vi.hoisted(() => vi.fn());

vi.mock('../stores/settings.svelte', () => ({
  settings: {
    updateField: updateFieldMock,
  },
}));

import { theme } from '../stores/theme.svelte';
import Sidebar from './Sidebar.svelte';

describe('Sidebar', () => {
  beforeEach(() => {
    updateFieldMock.mockReset();
    updateFieldMock.mockResolvedValue(undefined);
    theme.set('dark');
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it('displays dynamic theme label & aria-label reflecting resolved theme', () => {
    render(Sidebar, { props: { activeTab: 'record' } });

    const btn = screen.getByRole('button', { name: 'Theme: Dark. Switch to light theme' });
    expect(btn.textContent).toContain('Dark');

    flushSync(() => {
      theme.set('light');
    });

    const lightBtn = screen.getByRole('button', { name: 'Theme: Light. Switch to dark theme' });
    expect(lightBtn.textContent).toContain('Light');
  });

  it('toggles theme and persists the updated value without throwing on persistence failure', async () => {
    const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {});
    updateFieldMock.mockRejectedValueOnce(new Error('disk full'));

    render(Sidebar, { props: { activeTab: 'record' } });
    const btn = screen.getByRole('button', { name: 'Theme: Dark. Switch to light theme' });

    await fireEvent.click(btn);
    // Allow the async handleThemeToggle catch block to settle
    await Promise.resolve();

    expect(theme.current).toBe('light');
    expect(updateFieldMock).toHaveBeenCalledWith('theme', 'light');
    expect(warnSpy).toHaveBeenCalledWith('Failed to persist theme preference');
  });

  it('highlights the Settings footer button when activeTab is settings', () => {
    render(Sidebar, { props: { activeTab: 'settings' } });
    const settingsBtn = screen.getByRole('button', { name: 'Settings' });
    expect(settingsBtn.classList.contains('active')).toBe(true);
    expect(settingsBtn.getAttribute('aria-current')).toBe('page');

    cleanup();
    render(Sidebar, { props: { activeTab: 'record' } });
    const inactiveSettingsBtn = screen.getByRole('button', { name: 'Settings' });
    expect(inactiveSettingsBtn.classList.contains('active')).toBe(false);
    expect(inactiveSettingsBtn.getAttribute('aria-current')).toBeNull();
  });
});
