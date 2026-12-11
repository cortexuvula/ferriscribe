// @vitest-environment jsdom
/**
 * RsvpReader — self-contained light/dark theme scoping & theme toggle behavior.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup } from '@testing-library/svelte';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';

const mockState = vi.hoisted(() => ({
  rsvp: {
    state: {
      reader: { open: true, text: 'Patient presents with mild cough.', source: 'soap' as const },
      picker: { open: false, text: '', sections: [] },
    },
    closeAll: vi.fn(),
  },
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

vi.mock('../stores/rsvp.svelte', () => ({
  rsvp: mockState.rsvp,
}));

vi.mock('../stores/settings.svelte', () => ({
  settings: mockState.settings,
}));

import RsvpReader from './RsvpReader.svelte';

describe('RsvpReader theme isolation', () => {
  beforeEach(() => {
    mockState.rsvp.state.reader.open = true;
    mockState.settings.state.rsvp_dark_theme = true;
    mockState.settings.updateField.mockClear();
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
});
