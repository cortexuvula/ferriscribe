// @vitest-environment jsdom
import { render, screen, fireEvent, waitFor, cleanup } from '@testing-library/svelte';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { TERMS_OF_SERVICE_TEXT } from '../terms';

const mockExit = vi.fn();
vi.mock('@tauri-apps/plugin-process', () => ({
  exit: (...args: unknown[]) => mockExit(...args),
}));

const mockGetSettings = vi.fn();
const mockSaveSettings = vi.fn();
vi.mock('../api/settings', async (original) => ({
  ...(await original<typeof import('../api/settings')>()),
  getSettings: (...args: unknown[]) => mockGetSettings(...args),
  saveSettings: (...args: unknown[]) => mockSaveSettings(...args),
}));

import TermsGate from './TermsGate.svelte';
import { settings } from '../stores/settings.svelte';

const baseConfig = JSON.parse(JSON.stringify(settings.state));

beforeEach(async () => {
  vi.clearAllMocks();
  mockExit.mockResolvedValue(undefined);
  mockGetSettings.mockResolvedValue({ ...baseConfig, tos_accepted_at: null });
  mockSaveSettings.mockResolvedValue(undefined);
  await settings.load();
});

afterEach(cleanup);

describe('terms module (build-time raw import)', () => {
  it('imports the real TERMS_OF_SERVICE.md', () => {
    expect(TERMS_OF_SERVICE_TEXT).toContain('FERRISCRIBE TERMS OF SERVICE');
    expect(TERMS_OF_SERVICE_TEXT).toMatch(/Last updated:/);
  });

  it('contains the clauses the gate and About hint rely on', () => {
    const flat = TERMS_OF_SERVICE_TEXT.replace(/\s+/g, ' ');
    expect(flat).toContain('If you do not accept, do not use the software');
    expect(flat).toContain('continued use');
  });
});

describe('TermsGate component', () => {
  it('renders an accessible modal dialog with keyboard-scrollable ToS and cross-platform Quit button', () => {
    render(TermsGate);

    const dialog = screen.getByRole('dialog', { name: /Terms of Service/i });
    expect(dialog.getAttribute('aria-modal')).toBe('true');

    const scrollRegion = screen.getByRole('region', { name: /Terms of Service text/i });
    expect(scrollRegion.getAttribute('tabindex')).toBe('0');
    expect(scrollRegion.textContent).toContain('FERRISCRIBE TERMS OF SERVICE');

    expect(screen.getByRole('button', { name: /Quit FerriScribe/i })).toBeTruthy();
    expect(dialog.textContent).not.toContain('⌘Q');
  });

  it('always scopes data-theme="dark" on the gate even when the document is in light mode', () => {
    const prevTheme = document.documentElement.dataset.theme;
    document.documentElement.dataset.theme = 'light';
    try {
      render(TermsGate);
      const dialog = screen.getByRole('dialog', { name: /Terms of Service/i });
      expect(dialog.getAttribute('data-theme')).toBe('dark');
    } finally {
      if (prevTheme === undefined) {
        delete document.documentElement.dataset.theme;
      } else {
        document.documentElement.dataset.theme = prevTheme;
      }
    }
  });

  it('shows Saving… while persisting an ISO-8601 timestamp and disables duplicate clicks', async () => {
    let release!: () => void;
    mockSaveSettings.mockReturnValueOnce(
      new Promise<void>((resolve) => {
        release = resolve;
      }),
    );

    render(TermsGate);
    const acceptBtn = screen.getByRole('button', { name: /accept the Terms of Service/i }) as HTMLButtonElement;
    const quitBtn = screen.getByRole('button', { name: /Quit FerriScribe/i }) as HTMLButtonElement;

    await fireEvent.click(acceptBtn);

    expect(acceptBtn.disabled).toBe(true);
    expect(quitBtn.disabled).toBe(true);
    expect(acceptBtn.textContent).toContain('Saving…');

    release();
    await waitFor(() => expect(acceptBtn.disabled).toBe(false));

    expect(mockSaveSettings).toHaveBeenCalledTimes(1);
    const saved = mockSaveSettings.mock.calls[0][0] as { tos_accepted_at: string | null };
    expect(saved.tos_accepted_at).toBeTruthy();
    expect(Number.isNaN(Date.parse(saved.tos_accepted_at!))).toBe(false);
  });

  it('displays an alert and allows retry when saving acceptance fails', async () => {
    mockSaveSettings.mockRejectedValueOnce(new Error('disk full'));

    render(TermsGate);
    const acceptBtn = screen.getByRole('button', { name: /accept the Terms of Service/i });
    await fireEvent.click(acceptBtn);

    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('disk full');

    // Retry succeeds
    mockSaveSettings.mockResolvedValueOnce(undefined);
    await fireEvent.click(acceptBtn);
    await waitFor(() => expect(screen.queryByRole('alert')).toBeNull());
    expect(mockSaveSettings).toHaveBeenCalledTimes(2);
  });

  it('calls plugin-process exit(0) on Quit and falls back to window.close() if exit rejects', async () => {
    const closeSpy = vi.spyOn(window, 'close').mockImplementation(() => {});
    render(TermsGate);

    const quitBtn = screen.getByRole('button', { name: /Quit FerriScribe/i });
    await fireEvent.click(quitBtn);
    await waitFor(() => expect(mockExit).toHaveBeenCalledWith(0));
    expect(closeSpy).not.toHaveBeenCalled();

    mockExit.mockRejectedValueOnce(new Error('not in tauri'));
    await fireEvent.click(quitBtn);
    await waitFor(() => expect(closeSpy).toHaveBeenCalledTimes(1));
    closeSpy.mockRestore();
  });
});
