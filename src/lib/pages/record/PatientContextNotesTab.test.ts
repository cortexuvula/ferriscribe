// @vitest-environment jsdom
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup } from '@testing-library/svelte';
import { anyOverlayOpen, pushOverlay } from '../../stores/overlay';

const mockUpsertContextTemplate = vi.fn(async () => {});
vi.mock('../../api/contextTemplates', () => ({
  upsertContextTemplate: (...args: unknown[]) => mockUpsertContextTemplate(...(args as [])),
}));

const mockTemplatesLoad = vi.fn(async () => {});
const mockTemplatesState = vi.hoisted(() => ({
  list: [] as Array<{ name: string; body: string }>,
  load: () => mockTemplatesLoad(),
}));
vi.mock('../../stores/contextTemplates.svelte', () => ({
  contextTemplates: mockTemplatesState,
}));

import PatientContextNotesTab from './PatientContextNotesTab.svelte';

beforeEach(() => {
  vi.clearAllMocks();
  mockTemplatesState.list = [];
});

afterEach(cleanup);

describe('PatientContextNotesTab — Save as Template modal accessibility & overlay stack', () => {
  it('registers with pushOverlay so anyOverlayOpen() is true while open and false on close', async () => {
    render(PatientContextNotesTab, { contextText: 'Patient takes lisinopril 10mg daily.' });

    expect(anyOverlayOpen()).toBe(false);

    await fireEvent.click(screen.getByRole('button', { name: 'Save as template' }));

    const dialog = await screen.findByRole('dialog', { name: 'Save as Template' });
    expect(dialog.getAttribute('aria-modal')).toBe('true');
    expect(dialog.getAttribute('aria-labelledby')).toBe('save-template-modal-title');
    // Crucial for RecordTab Space-to-record protection: anyOverlayOpen() MUST be true!
    expect(anyOverlayOpen()).toBe(true);

    // Escape closes the modal and clears the overlay stack.
    await fireEvent.keyDown(window, { key: 'Escape' });
    expect(screen.queryByRole('dialog')).toBeNull();
    expect(anyOverlayOpen()).toBe(false);
  });

  it('respects topmost overlay ordering on Escape and cleans up on unmount', async () => {
    const { unmount } = render(PatientContextNotesTab, { contextText: 'Chart history notes' });

    await fireEvent.click(screen.getByRole('button', { name: 'Save as template' }));
    await screen.findByRole('dialog', { name: 'Save as Template' });
    expect(anyOverlayOpen()).toBe(true);

    // A stacked overlay above should absorb Escape.
    const topEl = document.createElement('div');
    const popTop = pushOverlay(topEl);
    await fireEvent.keyDown(window, { key: 'Escape' });
    expect(screen.getByRole('dialog', { name: 'Save as Template' })).toBeTruthy();

    popTop();
    unmount();
    expect(anyOverlayOpen()).toBe(false);
  });

  it('validates empty template name and saves non-empty template cleanly', async () => {
    render(PatientContextNotesTab, { contextText: 'Follow-up notes' });

    await fireEvent.click(screen.getByRole('button', { name: 'Save as template' }));
    await screen.findByRole('dialog', { name: 'Save as Template' });

    await fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    expect(screen.getByRole('alert').textContent).toContain('Name is required.');

    const input = screen.getByPlaceholderText('e.g. Follow-up visit');
    await fireEvent.input(input, { target: { value: 'Follow-up visit' } });
    await fireEvent.click(screen.getByRole('button', { name: 'Save' }));

    expect(mockUpsertContextTemplate).toHaveBeenCalledWith('Follow-up visit', 'Follow-up notes');
    expect(mockTemplatesLoad).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole('dialog')).toBeNull();
    expect(anyOverlayOpen()).toBe(false);
  });
});
