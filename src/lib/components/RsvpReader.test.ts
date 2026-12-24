// @vitest-environment jsdom
/**
 * RsvpReader — self-contained light/dark theme scoping & theme toggle behavior.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup } from '@testing-library/svelte';
import { tick } from 'svelte';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';

const mockState = vi.hoisted(() => ({
  rsvpData: {
    reader: { open: true, text: 'Patient presents with mild cough.', source: 'soap' as const },
    picker: { open: false, text: '', sections: [] as unknown[] },
  },
  setRsvpOpen: (_open: boolean) => {},
  closeAll: vi.fn(),
  settings: {
    state: {
      rsvp_dark_theme: true,
      rsvp_wpm: 300,
      rsvp_chunk_size: 1,
      rsvp_font_size: 48,
      rsvp_auto_start: false,
    },
    updateField: vi.fn().mockResolvedValue(undefined),
  },
}));

vi.mock('../stores/rsvp.svelte', async () => {
  const { writable, fromStore } = await import('svelte/store');
  const source = writable(mockState.rsvpData);
  const live = fromStore(source);
  mockState.setRsvpOpen = (open: boolean) => {
    mockState.rsvpData = {
      ...mockState.rsvpData,
      reader: { ...mockState.rsvpData.reader, open },
    };
    source.set(mockState.rsvpData);
  };
  return {
    rsvp: {
      get state() {
        return live.current;
      },
      closeAll: (...args: unknown[]) => mockState.closeAll(...args),
    },
  };
});

vi.mock('../stores/settings.svelte', () => ({
  settings: mockState.settings,
}));

import RsvpReader from './RsvpReader.svelte';

describe('RsvpReader theme isolation', () => {
  beforeEach(() => {
    mockState.setRsvpOpen(true);
    mockState.settings.state.rsvp_dark_theme = true;
    mockState.settings.state.rsvp_wpm = 300;
    mockState.settings.state.rsvp_font_size = 48;
    mockState.settings.state.rsvp_auto_start = false;
    mockState.settings.updateField.mockReset();
    mockState.settings.updateField.mockResolvedValue(undefined);
    mockState.closeAll.mockClear();
  });

  afterEach(cleanup);

  it('applies .dark class when rsvp_dark_theme is true and toggles via button', async () => {
    const { container } = render(RsvpReader);
    const backdrop = container.querySelector('.backdrop');
    expect(backdrop?.classList.contains('dark')).toBe(true);

    const toggleBtn = screen.getByRole('button', { name: 'Switch reader to light theme' });
    await fireEvent.click(toggleBtn);
    expect(mockState.settings.updateField).toHaveBeenCalledWith('rsvp_dark_theme', false);
  });

  it('omits .dark class when rsvp_dark_theme is false', () => {
    mockState.settings.state.rsvp_dark_theme = false;
    const { container } = render(RsvpReader);
    const backdrop = container.querySelector('.backdrop');
    expect(backdrop?.classList.contains('dark')).toBe(false);
    expect(screen.getByRole('button', { name: 'Switch reader to dark theme' })).toBeTruthy();
  });

  it('scopes self-contained light & dark CSS custom properties and clears slider box chrome', () => {
    const src = readFileSync(resolve(__dirname, 'RsvpReader.svelte'), 'utf8');
    expect(src).toContain('.backdrop:not(.dark)');
    expect(src).toContain('.backdrop.dark');
    for (const token of [
      '--rsvp-bg',
      '--rsvp-surface',
      '--rsvp-text',
      '--rsvp-text-secondary',
      '--rsvp-border',
      '--rsvp-bar-bg',
      '--rsvp-close-hover',
      '--rsvp-accent',
      '--rsvp-accent-text',
    ]) {
      expect(src).toContain(`${token}:`);
    }
    // Never fall back to invisible white-on-white rgba(255,255,255,0.1) or global --bg-secondary on controls
    expect(src).not.toContain('rgba(255,255,255,0.1)');
    expect(src).not.toContain('background: var(--bg-secondary)');
    // Range slider clears global input box chrome
    expect(src).toMatch(/input\[type="range"\][\s\S]*border:\s*none/);
    expect(src).toMatch(/input\[type="range"\][\s\S]*background:\s*transparent/);
  });

  it('clears playback and auto-start timers when closed externally via rsvp.closeAll() (#41)', async () => {
    vi.useFakeTimers();
    try {
      mockState.settings.state.rsvp_auto_start = true;
      render(RsvpReader);
      await tick();

      // Auto-start timer is scheduled; advance past 500ms so playback timer is running.
      vi.advanceTimersByTime(600);
      expect(vi.getTimerCount()).toBeGreaterThan(0);

      // External close bypasses local close() — $effect cleanup must clear all timers.
      mockState.setRsvpOpen(false);
      await tick();
      expect(vi.getTimerCount()).toBe(0);
    } finally {
      vi.useRealTimers();
    }
  });

  it('catches rejected settings.updateField() and reverts range sliders on failure (#41)', async () => {
    mockState.settings.updateField.mockRejectedValue(new Error('disk full'));
    render(RsvpReader);

    const wpmSlider = screen.getByLabelText(/WPM/i) as HTMLInputElement;
    wpmSlider.value = '600';
    await fireEvent.change(wpmSlider);
    await tick();
    expect(wpmSlider.value).toBe('300');

    const fontSlider = screen.getByLabelText(/Font/i) as HTMLInputElement;
    fontSlider.value = '72';
    await fireEvent.change(fontSlider);
    await tick();
    expect(fontSlider.value).toBe('48');

    // Buttons must also swallow rejected updateField without unhandled rejection.
    await fireEvent.click(screen.getByRole('button', { name: 'Switch reader to light theme' }));
    await tick();
  });
});
