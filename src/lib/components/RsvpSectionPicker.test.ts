// @vitest-environment jsdom
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup } from '@testing-library/svelte';
import { anyOverlayOpen, pushOverlay } from '../stores/overlay';
import { rsvp } from '../stores/rsvp.svelte';

vi.mock('../stores/settings.svelte', () => ({
  settings: {
    state: {
      rsvp_remember_sections: false,
      rsvp_remembered_sections: [] as string[],
    },
    updateField: vi.fn(),
  },
}));

import RsvpSectionPicker from './RsvpSectionPicker.svelte';

const sampleSoap = [
  'Subjective:',
  'Patient reports mild headache for two days.',
  '',
  'Assessment:',
  'Tension headache without red flags.',
].join('\n');

beforeEach(() => {
  rsvp.closeAll();
});

afterEach(() => {
  cleanup();
  rsvp.closeAll();
});

describe('RsvpSectionPicker — overlay stack, Escape, and ARIA semantics', () => {
  it('renders accessible dialog with aria-labelledby and registers with pushOverlay', async () => {
    render(RsvpSectionPicker);
    expect(anyOverlayOpen()).toBe(false);

    rsvp.openSoap(sampleSoap);

    const dialog = await screen.findByRole('dialog', { name: 'Choose sections to read' });
    expect(dialog.getAttribute('aria-modal')).toBe('true');
    expect(dialog.getAttribute('aria-labelledby')).toBe('rsvp-section-picker-title');
    expect(anyOverlayOpen()).toBe(true);

    // Escape closes the picker and unregisters from the overlay stack.
    await fireEvent.keyDown(window, { key: 'Escape' });
    expect(rsvp.state.picker.open).toBe(false);
    expect(screen.queryByRole('dialog')).toBeNull();
    expect(anyOverlayOpen()).toBe(false);
  });

  it('respects topmost overlay ordering on Escape and transitions cleanly to reader on Start reading', async () => {
    render(RsvpSectionPicker);
    rsvp.openSoap(sampleSoap);
    await screen.findByRole('dialog', { name: 'Choose sections to read' });

    const topEl = document.createElement('div');
    const popTop = pushOverlay(topEl);
    await fireEvent.keyDown(window, { key: 'Escape' });
    expect(rsvp.state.picker.open).toBe(true);
    popTop();

    await fireEvent.click(screen.getByRole('button', { name: 'Start reading' }));
    expect(rsvp.state.picker.open).toBe(false);
    expect(rsvp.state.reader.open).toBe(true);
    expect(anyOverlayOpen()).toBe(false);
  });
});
