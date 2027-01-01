// @vitest-environment jsdom
/**
 * Integration test between Prompts.svelte and the real SettingsStore:
 * switching specialties updates `settings.state.specialty` optimistically
 * before `save_settings` commits to SQLite. Prompts.svelte MUST wait for
 * `settings.committedState` before invoking `getSpecialtyPackPrompt` so it
 * never races `save_settings` and reads the old specialty from SQLite.
 */
import { render, screen, fireEvent, waitFor, cleanup } from '@testing-library/svelte';
import { describe, expect, it, vi, beforeEach, afterEach } from 'vitest';
import type { SpecialtyPackInfo } from '../../api/specialty';

const mockGetSettings = vi.hoisted(() => vi.fn());
const mockSaveSettings = vi.hoisted(() => vi.fn());
const mockListPacks = vi.hoisted(() =>
  vi.fn(async (): Promise<SpecialtyPackInfo[]> => []),
);
const mockGetPackPrompt = vi.hoisted(() => vi.fn(async (): Promise<string | null> => null));
const mockGetDefaultPrompt = vi.hoisted(
  () => vi.fn(async (docType: string) => `DEFAULT PROMPT (${docType})`),
);

vi.mock('../../api/settings', async (original) => ({
  ...(await original<typeof import('../../api/settings')>()),
  getSettings: (...args: unknown[]) => mockGetSettings(...args),
  saveSettings: (...args: unknown[]) => mockSaveSettings(...args),
}));
vi.mock('../../api/prompts', () => ({
  getDefaultPrompt: mockGetDefaultPrompt,
}));
vi.mock('../../api/specialty', () => ({
  listSpecialtyPacks: mockListPacks,
  getSpecialtyPackPrompt: mockGetPackPrompt,
}));
vi.mock('../../stores/toasts.svelte', () => ({
  toasts: { error: vi.fn(), success: vi.fn(), info: vi.fn() },
}));
vi.mock('../../stores/confirm.svelte', () => ({
  confirmDialog: vi.fn(async () => true),
}));

import Prompts from './Prompts.svelte';
import { settings } from '../../stores/settings.svelte';

const baseConfig = JSON.parse(JSON.stringify(settings.state));

const CUSTOM_PACK: SpecialtyPackInfo = {
  id: 'my-specialty',
  name: 'My Specialty',
  version: '1.0.0',
  description: 'Custom user specialty pack',
  icon: null,
  source: 'user',
  provided_prompts: ['soap'],
};

function textarea(): HTMLTextAreaElement {
  return screen.getByRole('textbox') as HTMLTextAreaElement;
}

describe('Prompts specialty switch waits for committed settings save', () => {
  beforeEach(async () => {
    vi.clearAllMocks();
    mockGetSettings.mockResolvedValue({
      ...baseConfig,
      specialty: null,
      custom_soap_prompt: null,
    });
    mockSaveSettings.mockResolvedValue(undefined);
    mockListPacks.mockResolvedValue([CUSTOM_PACK]);
    mockGetPackPrompt.mockResolvedValue('MY SPECIALTY BODY\n\n---\n\nSAFETY');
    await settings.load();
  });

  afterEach(cleanup);

  it('does not fetch getSpecialtyPackPrompt until save_settings commits the new specialty', async () => {
    let resolveSave!: () => void;
    mockSaveSettings.mockImplementationOnce(
      () => new Promise<void>((resolve) => { resolveSave = resolve; }),
    );

    render(Prompts);
    await waitFor(() => expect(textarea().value).toBe('DEFAULT PROMPT (soap)'));

    const select = screen.getByLabelText('Specialty') as HTMLSelectElement;
    await waitFor(() =>
      expect(Array.from(select.options).map((o) => o.value)).toEqual(['', 'my-specialty']),
    );

    // Switch specialty — saveSettings is held pending (SQLite not yet updated).
    await fireEvent.change(select, { target: { value: 'my-specialty' } });
    await waitFor(() => expect(mockSaveSettings).toHaveBeenCalledTimes(1));

    // Optimistic UI state already shows 'my-specialty', but backend prompt fetch
    // MUST NOT have raced ahead before SQLite commits.
    expect(settings.state.specialty).toBe('my-specialty');
    expect(settings.committedState?.specialty).toBeNull();
    expect(mockGetPackPrompt).not.toHaveBeenCalled();

    // Now SQLite commits → committedState updates → Prompts fetches and displays the pack prompt.
    resolveSave();
    await waitFor(() =>
      expect(textarea().value).toBe('MY SPECIALTY BODY\n\n---\n\nSAFETY'),
    );
    expect(mockGetPackPrompt).toHaveBeenCalledTimes(1);
    expect(mockGetPackPrompt).toHaveBeenCalledWith('soap');
  });
});
