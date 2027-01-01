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

const mockListSpecialtyPacks = vi.fn();
vi.mock('../../api/specialty', () => ({
  listSpecialtyPacks: (...args: unknown[]) => mockListSpecialtyPacks(...args),
}));

import StepLanguage from './StepLanguage.svelte';
import { settings } from '../../stores/settings.svelte';
import { TRANSCRIPTION_LANGUAGES } from '../../constants/languages';

const baseConfig = JSON.parse(JSON.stringify(settings.state));

beforeEach(async () => {
  vi.clearAllMocks();
  mockGetSettings.mockResolvedValue({
    ...baseConfig,
    language: 'en-US',
    translation_provider_language: 'en',
    specialty: null,
  });
  mockSaveSettings.mockResolvedValue(undefined);
  mockListSpecialtyPacks.mockResolvedValue([
    {
      id: 'family-medicine',
      name: 'Family Medicine',
      version: '1.0.0',
      description: 'Default primary care prompts.',
      icon: null,
      source: 'bundled',
      provided_prompts: ['soap'],
    },
    {
      id: 'cardiology',
      name: 'Cardiology',
      version: '1.0.0',
      description: 'Cardiovascular SOAP prompts.',
      icon: '❤️',
      source: 'bundled',
      provided_prompts: ['soap'],
    },
    {
      id: 'broken-pack',
      name: 'Broken',
      version: '1.0.0',
      description: 'Should be filtered out.',
      icon: null,
      source: 'user',
      provided_prompts: [],
      error: 'bad manifest',
    },
  ]);
  await settings.load();
});

afterEach(cleanup);

describe('StepLanguage', () => {
  it('renders all 16 shared languages and usable specialty packs', async () => {
    render(StepLanguage, { props: { onNext: vi.fn(), onBack: vi.fn(), onSkip: vi.fn() } });

    const langSelect = screen.getByLabelText(/Transcription language/i) as HTMLSelectElement;
    expect(langSelect.options.length).toBe(TRANSCRIPTION_LANGUAGES.length);
    expect(TRANSCRIPTION_LANGUAGES.length).toBe(16);

    const specSelect = screen.getByLabelText(/Clinical specialty pack/i) as HTMLSelectElement;
    await waitFor(() => expect(specSelect.disabled).toBe(false));
    const optionValues = Array.from(specSelect.options).map((o) => o.value);
    expect(optionValues).toEqual(['', 'cardiology']);
  });

  it('persists language, specialty, and syncs translation_provider_language', async () => {
    const onNext = vi.fn();
    render(StepLanguage, { props: { onNext, onBack: vi.fn(), onSkip: vi.fn() } });

    const langSelect = screen.getByLabelText(/Transcription language/i);
    const specSelect = screen.getByLabelText(/Clinical specialty pack/i) as HTMLSelectElement;
    await waitFor(() => expect(specSelect.disabled).toBe(false));

    await fireEvent.change(langSelect, { target: { value: 'es-ES' } });
    await fireEvent.change(specSelect, { target: { value: 'cardiology' } });
    await fireEvent.click(screen.getByRole('button', { name: /Next/i }));

    await waitFor(() => expect(onNext).toHaveBeenCalledTimes(1));
    expect(mockSaveSettings).toHaveBeenCalledWith(
      expect.objectContaining({
        language: 'es-ES',
        specialty: 'cardiology',
        translation_provider_language: 'es',
      }),
    );
  });

  it('shows Cohere compatibility note when Auto-detect or Hindi is selected', async () => {
    render(StepLanguage, { props: { onNext: vi.fn(), onBack: vi.fn(), onSkip: vi.fn() } });

    const langSelect = screen.getByLabelText(/Transcription language/i);
    await fireEvent.change(langSelect, { target: { value: 'hi-IN' } });
    expect(document.body.textContent).toContain('Cohere Transcribe');
  });

  it('guards against double-click races and renders an alert on save error', async () => {
    let rejectSave!: (err: Error) => void;
    mockSaveSettings.mockReturnValueOnce(
      new Promise<void>((_resolve, reject) => {
        rejectSave = reject;
      }),
    );

    const onNext = vi.fn();
    render(StepLanguage, { props: { onNext, onBack: vi.fn(), onSkip: vi.fn() } });

    const nextBtn = screen.getByRole('button', { name: /Next/i }) as HTMLButtonElement;
    await fireEvent.click(nextBtn);
    await fireEvent.click(nextBtn);

    expect(nextBtn.disabled).toBe(true);
    expect(mockSaveSettings).toHaveBeenCalledTimes(1);

    rejectSave(new Error('save failed'));
    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('save failed');
    expect(onNext).not.toHaveBeenCalled();
  });

  it('refreshes specialty packs on window focus with race fencing', async () => {
    render(StepLanguage, { props: { onNext: vi.fn(), onBack: vi.fn(), onSkip: vi.fn() } });
    const specSelect = screen.getByLabelText(/Clinical specialty pack/i) as HTMLSelectElement;
    await waitFor(() => expect(specSelect.disabled).toBe(false));
    expect(Array.from(specSelect.options).map((o) => o.value)).toEqual(['', 'cardiology']);

    mockListSpecialtyPacks.mockResolvedValueOnce([
      {
        id: 'cardiology',
        name: 'Cardiology',
        version: '1.0.0',
        description: 'Cardiovascular SOAP prompts.',
        icon: '❤️',
        source: 'bundled',
        provided_prompts: ['soap'],
      },
      {
        id: 'custom-derm',
        name: 'Custom Derm',
        version: '1.0.0',
        description: 'User dermatology pack.',
        icon: null,
        source: 'user',
        provided_prompts: ['soap'],
      },
    ]);
    window.dispatchEvent(new Event('focus'));

    await waitFor(() =>
      expect(Array.from(specSelect.options).map((o) => o.value)).toEqual([
        '',
        'cardiology',
        'custom-derm',
      ]),
    );
  });
});
