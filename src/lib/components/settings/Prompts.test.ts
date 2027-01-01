// @vitest-environment jsdom
/**
 * Prompts.svelte — the prompt editor must show the prompt that is actually
 * in effect: custom > selected specialty pack (assembled, exactly what
 * generation sends) > built-in default. Regression for the pane that kept
 * showing the built-in default after selecting a specialty pack.
 */
import { render, screen, fireEvent, waitFor, cleanup } from '@testing-library/svelte';
import { describe, expect, it, vi, beforeEach, afterEach } from 'vitest';
import Prompts from './Prompts.svelte';
import About from './About.svelte';
import type { SpecialtyPackInfo } from '../../api/specialty';
import type { IcdMode } from '../../icd';
import { toasts } from '../../stores/toasts.svelte';
import { confirmDialog } from '../../stores/confirm.svelte';

const mockState = vi.hoisted(() => ({
  specialty: null as string | null,
  icd_version: 'icd9' as IcdMode,
  custom_soap_prompt: null as string | null,
  custom_referral_prompt: null as string | null,
  custom_letter_prompt: null as string | null,
  custom_synopsis_prompt: null as string | null,
  custom_peer_discussion_prompt: null as string | null,
  auto_update_check: true,
  tos_accepted_at: null as string | null,
}));

const mockUpdateField = vi.hoisted(() => vi.fn(async () => {}));
const mockListPacks = vi.hoisted(() =>
  vi.fn(async (): Promise<SpecialtyPackInfo[]> => []),
);
const mockGetPackPrompt = vi.hoisted(() => vi.fn(async (): Promise<string | null> => null));
const mockGetDefaultPrompt = vi.hoisted(
  () => vi.fn(async (docType: string) => `DEFAULT PROMPT (${docType})`),
);

vi.mock('../../stores/settings.svelte', () => ({
  settings: { state: mockState, updateField: mockUpdateField },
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
vi.mock('../../stores/updater.svelte', () => ({
  updater: {
    state: 'idle',
    lastCheckedAt: null,
    availableVersion: null,
    downloadProgress: 0,
    pendingRestart: null,
    restartError: null,
    errorMessage: null,
    startAutoCheck: vi.fn(),
    stopAutoCheck: vi.fn(),
    checkForUpdate: vi.fn(),
    downloadAndInstall: vi.fn(),
    relaunch: vi.fn(),
  },
}));
vi.mock('@tauri-apps/plugin-dialog', () => ({
  save: vi.fn(async () => null),
}));
vi.mock('../../api/support', () => ({
  exportSupportBundle: vi.fn(async () => {}),
}));

const PSYCHIATRY = {
  id: 'psychiatry',
  name: 'Psychiatry',
  version: '1.0.0',
  description: 'Psychiatric SOAP variant',
  icon: null,
  source: 'bundled' as const,
  provided_prompts: ['soap' as const],
};

const ASSEMBLED_PSYCHIATRY = 'PSYCHIATRY PACK BODY\n\n---\n\nSAFETY RULES — locked block';

function textarea(): HTMLTextAreaElement {
  return screen.getByRole('textbox') as HTMLTextAreaElement;
}

function resetState() {
  mockState.specialty = null;
  mockState.icd_version = 'icd9';
  mockState.custom_soap_prompt = null;
  mockState.custom_referral_prompt = null;
  mockState.custom_letter_prompt = null;
  mockState.custom_synopsis_prompt = null;
  mockState.custom_peer_discussion_prompt = null;
}

describe('Prompts editor prompt source', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    resetState();
    mockListPacks.mockResolvedValue([]);
  });
  afterEach(cleanup);

  it('restores the document selector and draft when discard is cancelled', async () => {
    render(Prompts);
    await waitFor(() => expect(textarea().value).toBe('DEFAULT PROMPT (soap)'));
    await fireEvent.input(textarea(), { target: { value: 'UNSAVED SYNTHETIC DRAFT' } });
    vi.mocked(confirmDialog).mockResolvedValueOnce(false);
    const select = screen.getByLabelText('Document type') as HTMLSelectElement;
    await fireEvent.change(select, { target: { value: 'referral' } });
    await waitFor(() => expect(select.value).toBe('soap'));
    expect(confirmDialog).toHaveBeenCalledWith(expect.objectContaining({ title: 'Discard prompt changes?' }));
    expect(textarea().value).toBe('UNSAVED SYNTHETIC DRAFT');
    expect(mockGetDefaultPrompt).not.toHaveBeenCalledWith('referral');
    expect(mockUpdateField).not.toHaveBeenCalled();
  });

  it('loads the selected document only after accepting discard', async () => {
    render(Prompts);
    await waitFor(() => expect(textarea().value).toBe('DEFAULT PROMPT (soap)'));
    await fireEvent.input(textarea(), { target: { value: 'UNSAVED SYNTHETIC DRAFT' } });
    let accept!: (value: boolean) => void;
    vi.mocked(confirmDialog).mockImplementationOnce(() => new Promise(resolve => { accept = resolve; }));
    const select = screen.getByLabelText('Document type') as HTMLSelectElement;
    await fireEvent.change(select, { target: { value: 'referral' } });
    expect(textarea().value).toBe('UNSAVED SYNTHETIC DRAFT');
    expect(mockGetDefaultPrompt).not.toHaveBeenCalledWith('referral');
    accept(true);
    await waitFor(() => expect(textarea().value).toBe('DEFAULT PROMPT (referral)'));
    expect(select.value).toBe('referral');
    expect(mockUpdateField).not.toHaveBeenCalled();
  });

  it('keeps source and explicit actions outside collapsed Help', async () => {
    mockState.custom_soap_prompt = 'SYNTHETIC CUSTOM';
    render(Prompts);
    await waitFor(() => expect(textarea().value).toBe('SYNTHETIC CUSTOM'));
    expect(screen.getByText('Help').closest('details')!.open).toBe(false);
    expect(screen.getByText('custom').closest('details')).toBeNull();
    expect(screen.getByRole('button', { name: 'Save as custom' }).closest('details')).toBeNull();
    expect(screen.getByRole('button', { name: 'Reset to default' }).closest('details')).toBeNull();
  });

  it('shows the built-in default when no specialty is selected', async () => {
    render(Prompts);
    await waitFor(() => expect(textarea().value).toBe('DEFAULT PROMPT (soap)'));
    expect(mockGetDefaultPrompt).toHaveBeenCalledWith('soap');
    expect(mockGetPackPrompt).not.toHaveBeenCalled();
    expect(screen.getByText('default')).toBeTruthy();
  });

  it('shows the assembled pack prompt once the selected pack serves the doc type', async () => {
    mockState.specialty = 'psychiatry';
    mockListPacks.mockResolvedValue([PSYCHIATRY]);
    mockGetPackPrompt.mockResolvedValue(ASSEMBLED_PSYCHIATRY);

    render(Prompts);
    // The pack list arrives async — the editor must settle on the PACK
    // prompt (with the safety block), not stay on the default it may have
    // shown for a frame.
    await waitFor(() =>
      expect(textarea().value).toBe(ASSEMBLED_PSYCHIATRY),
    );
    expect(mockGetPackPrompt).toHaveBeenCalledWith('soap');
    expect(textarea().value).not.toContain('DEFAULT PROMPT');
    // Status line + explanatory note name the pack.
    expect(screen.getByText('Psychiatry (+ safety block)')).toBeTruthy();
    expect(screen.getByText(/Psychiatry pack prompt is shown above/)).toBeTruthy();
  });

  it('falls back to the built-in default for doc types the pack does not provide', async () => {
    mockState.specialty = 'psychiatry';
    mockListPacks.mockResolvedValue([PSYCHIATRY]);

    render(Prompts);
    await waitFor(() =>
      expect(screen.getByLabelText('Document type')).toBeTruthy(),
    );
    await fireEvent.change(screen.getByLabelText('Document type'), { target: { value: 'synopsis' } });
    await waitFor(() => expect(textarea().value).toBe('DEFAULT PROMPT (synopsis)'));
    // Psychiatry only provides soap — no pack fetch for synopsis.
    expect(mockGetPackPrompt).not.toHaveBeenCalledWith('synopsis');
  });

  it('notes on the Letter prompt card that Letter Audiences override custom and specialty letter prompts', async () => {
    render(Prompts);
    await waitFor(() => expect(textarea().value).toBe('DEFAULT PROMPT (soap)'));
    expect(screen.queryByText(/Letter Audience on the Generate tab overrides/i)).toBeNull();

    await fireEvent.change(screen.getByLabelText('Document type'), { target: { value: 'letter' } });
    await waitFor(() => expect(textarea().value).toBe('DEFAULT PROMPT (letter)'));
    expect(screen.getByText(/Letter Audience on the Generate tab overrides/i)).toBeTruthy();
  });

  it('still shows the custom prompt when one is saved (custom beats the pack)', async () => {
    mockState.specialty = 'psychiatry';
    mockState.custom_soap_prompt = 'MY CUSTOM SOAP PROMPT';
    mockListPacks.mockResolvedValue([PSYCHIATRY]);

    render(Prompts);
    await waitFor(() => expect(textarea().value).toBe('MY CUSTOM SOAP PROMPT'));
    expect(mockGetPackPrompt).not.toHaveBeenCalled();
    expect(screen.getByText('custom')).toBeTruthy();
    // The override warning names the pack (arrives with the pack list).
    await waitFor(() =>
      expect(screen.getByText(/overrides the Psychiatry pack/)).toBeTruthy(),
    );
  });

  it('saving edits to the displayed pack text creates a custom override', async () => {
    mockState.specialty = 'psychiatry';
    mockListPacks.mockResolvedValue([PSYCHIATRY]);
    mockGetPackPrompt.mockResolvedValue(ASSEMBLED_PSYCHIATRY);

    render(Prompts);
    await waitFor(() => expect(textarea().value).toBe(ASSEMBLED_PSYCHIATRY));

    await fireEvent.input(textarea(), {
      target: { value: `${ASSEMBLED_PSYCHIATRY}\nEDITED LINE` },
    });
    await fireEvent.click(screen.getByRole('button', { name: 'Save as custom' }));
    await waitFor(() =>
      expect(mockUpdateField).toHaveBeenCalledWith(
        'custom_soap_prompt',
        `${ASSEMBLED_PSYCHIATRY}\nEDITED LINE`,
      ),
    );
  });

  it('#28.4: saving a whitespace-only prompt clears the custom override to null instead of saving whitespace', async () => {
    mockState.custom_soap_prompt = 'OLD CUSTOM PROMPT';
    render(Prompts);
    await waitFor(() => expect(textarea().value).toBe('OLD CUSTOM PROMPT'));

    mockUpdateField.mockImplementationOnce(async () => {
      mockState.custom_soap_prompt = null;
    });
    await fireEvent.input(textarea(), { target: { value: '   \n\t  ' } });
    await fireEvent.click(screen.getByRole('button', { name: 'Save as custom' }));

    await waitFor(() =>
      expect(mockUpdateField).toHaveBeenCalledWith('custom_soap_prompt', null),
    );
    await waitFor(() => expect(textarea().value).toBe('DEFAULT PROMPT (soap)'));
  });

  it('a reset confirmed after switching prompt types clears the custom but never loads the old doc under the new heading', async () => {
    mockState.custom_soap_prompt = 'MY CUSTOM SOAP PROMPT';

    // Hold the reset confirmation open while the user switches doc type.
    let resolveConfirm!: (v: boolean) => void;
    const confirmHeld = new Promise<boolean>((resolve) => {
      resolveConfirm = resolve;
    });
    vi.mocked(confirmDialog).mockImplementationOnce(() => confirmHeld);

    render(Prompts);
    await waitFor(() => expect(textarea().value).toBe('MY CUSTOM SOAP PROMPT'));

    // Reset (soap) → dialog pending → switch to synopsis while it is open.
    await fireEvent.click(screen.getByRole('button', { name: 'Reset to default' }));
    await fireEvent.change(screen.getByLabelText('Document type'), { target: { value: 'synopsis' } });
    await waitFor(() => expect(textarea().value).toBe('DEFAULT PROMPT (synopsis)'));

    resolveConfirm(true);
    await waitFor(() =>
      expect(mockUpdateField).toHaveBeenCalledWith('custom_soap_prompt', null),
    );
    // The editor must still show the SYNOPSIS prompt — not reload soap.
    await new Promise((r) => setTimeout(r, 25));
    expect(textarea().value).toBe('DEFAULT PROMPT (synopsis)');
  });

  it('surfaces a load failure instead of a silently blank editor', async () => {
    mockState.specialty = 'psychiatry';
    mockListPacks.mockResolvedValue([PSYCHIATRY]);
    mockGetPackPrompt.mockRejectedValue(
      new Error('Specialty pack "psychiatry" soap prompt too large: 60000 chars'),
    );

    render(Prompts);
    await waitFor(() =>
      expect(vi.mocked(toasts.error)).toHaveBeenCalledWith(
        expect.stringContaining('Could not load the prompt'),
      ),
    );
    // The editor lands in the explicit failure state (blank + toast), not a
    // half-loaded prompt pretending to be the pack.
    expect(textarea().value).toBe('');
  });

  it('renders the ICD Coding System selector with 3 options and persists changes', async () => {
    render(Prompts);
    const select = screen.getByLabelText('ICD Coding System') as HTMLSelectElement;
    const values = Array.from(select.options).map((o) => o.value);
    expect(values).toEqual(['icd9', 'icd10', 'icd11']);
    expect(select.value).toBe('icd9');

    await fireEvent.change(select, { target: { value: 'icd11' } });
    await waitFor(() =>
      expect(mockUpdateField).toHaveBeenCalledWith('icd_version', 'icd11'),
    );

    await fireEvent.change(select, { target: { value: 'icd10' } });
    await waitFor(() =>
      expect(mockUpdateField).toHaveBeenCalledWith('icd_version', 'icd10'),
    );
  });

  it('preserves legacy "both" option only when saved icd_version is "both"', async () => {
    mockState.icd_version = 'both';
    render(Prompts);
    const select = screen.getByLabelText('ICD Coding System') as HTMLSelectElement;
    const values = Array.from(select.options).map((o) => o.value);
    expect(values).toEqual(['icd9', 'icd10', 'icd11', 'both']);
    expect(select.value).toBe('both');
  });

  it('shows an error toast when saving ICD Coding System fails', async () => {
    mockUpdateField.mockRejectedValueOnce(new Error('DB write failed'));
    render(Prompts);
    const select = screen.getByLabelText('ICD Coding System') as HTMLSelectElement;
    await fireEvent.change(select, { target: { value: 'icd11' } });
    await waitFor(() =>
      expect(vi.mocked(toasts.error)).toHaveBeenCalledWith(
        expect.stringContaining('Could not save the ICD coding system'),
      ),
    );
  });

  it('About.svelte displays BC MSP, CDC/CMS ICD-10-CM, and WHO ICD-11 CC BY-ND 3.0 IGO attributions', () => {
    vi.stubGlobal('__APP_VERSION__', '0.91.0');
    try {
      render(About);
      expect(screen.getByText(/British Columbia Medical Services Plan/)).toBeTruthy();
      expect(screen.getByText(/CDC \/ CMS FY2026 ICD-10-CM/)).toBeTruthy();
      expect(screen.getByText(/CC BY-ND 3\.0 IGO/)).toBeTruthy();
      expect(screen.getByText(/Official WHO titles and official WHO URIs are preserved unmodified/)).toBeTruthy();
      expect(screen.getByText(/application-derived display helpers distinct from official WHO titles/)).toBeTruthy();
    } finally {
      vi.unstubAllGlobals();
    }
  });
});

const CUSTOM_ONCOLOGY: SpecialtyPackInfo = {
  id: 'custom-oncology',
  name: 'Oncology Custom',
  version: '1.0.0',
  description: 'User oncology pack',
  icon: null,
  source: 'user',
  provided_prompts: ['soap'],
};

const CUSTOM_ONCOLOGY_V2: SpecialtyPackInfo = {
  ...CUSTOM_ONCOLOGY,
  version: '2.0.0',
  description: 'Updated user oncology pack',
  provided_prompts: ['soap', 'referral'],
};

const BROKEN_CUSTOM_PACK: SpecialtyPackInfo = {
  id: '',
  name: 'custom-oncology',
  version: '',
  description: '',
  icon: null,
  source: 'user',
  provided_prompts: [],
  error: 'custom-oncology: manifest.json is not valid JSON',
};

describe('Prompts specialty pack live refresh', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    resetState();
    mockListPacks.mockResolvedValue([]);
    mockGetPackPrompt.mockResolvedValue(null);
  });
  afterEach(() => {
    vi.restoreAllMocks();
    cleanup();
  });

  it('discovers newly added custom packs when the window regains focus', async () => {
    mockListPacks.mockResolvedValueOnce([PSYCHIATRY]);
    render(Prompts);

    const select = screen.getByLabelText('Specialty') as HTMLSelectElement;
    await waitFor(() =>
      expect(Array.from(select.options).map((o) => o.value)).toEqual(['', 'psychiatry']),
    );

    mockListPacks.mockResolvedValueOnce([PSYCHIATRY, CUSTOM_ONCOLOGY]);
    window.dispatchEvent(new Event('focus'));

    await waitFor(() =>
      expect(Array.from(select.options).map((o) => o.value)).toEqual([
        '',
        'psychiatry',
        'custom-oncology',
      ]),
    );
    expect(screen.getByText(/Oncology Custom — v1\.0\.0 \(user\)/)).toBeTruthy();
  });

  it('refreshes when document becomes visible (ignoring hidden transitions) and clears fixed pack errors', async () => {
    mockState.specialty = 'custom-oncology';
    mockListPacks.mockResolvedValueOnce([BROKEN_CUSTOM_PACK]);
    render(Prompts);

    await waitFor(() =>
      expect(screen.getByText(/Pack folder “custom-oncology” could not be loaded/)).toBeTruthy(),
    );
    expect(screen.getByText(/The selected specialty pack is missing or broken/)).toBeTruthy();
    await waitFor(() => expect(textarea().value).toBe('DEFAULT PROMPT (soap)'));

    // Transitioning to hidden must NOT re-scan packs.
    const visSpy = vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('hidden');
    document.dispatchEvent(new Event('visibilitychange'));
    expect(mockListPacks).toHaveBeenCalledTimes(1);

    // Fixing the pack on disk and returning to visible clears both warnings
    // and loads the fixed pack's assembled prompt into the editor.
    mockListPacks.mockResolvedValueOnce([CUSTOM_ONCOLOGY]);
    mockGetPackPrompt.mockResolvedValueOnce('ONCOLOGY FIXED BODY\n\n---\n\nSAFETY');
    visSpy.mockReturnValue('visible');
    document.dispatchEvent(new Event('visibilitychange'));

    await waitFor(() =>
      expect(textarea().value).toBe('ONCOLOGY FIXED BODY\n\n---\n\nSAFETY'),
    );
    expect(screen.queryByText(/Pack folder “custom-oncology” could not be loaded/)).toBeNull();
    expect(screen.queryByText(/The selected specialty pack is missing or broken/)).toBeNull();
    expect(screen.getByText('User oncology pack')).toBeTruthy();
  });

  it('manual Refresh picks up edited prompt body on disk even when manifest metadata is unchanged, and handles removal', async () => {
    mockState.specialty = 'custom-oncology';
    mockListPacks.mockResolvedValueOnce([CUSTOM_ONCOLOGY]);
    mockGetPackPrompt.mockResolvedValueOnce('ONCOLOGY PROMPT V1\n\n---\n\nSAFETY');
    render(Prompts);

    await waitFor(() =>
      expect(textarea().value).toBe('ONCOLOGY PROMPT V1\n\n---\n\nSAFETY'),
    );

    // Edit soap_prompt.md on disk without changing pack id or provided_prompts.
    mockListPacks.mockResolvedValueOnce([CUSTOM_ONCOLOGY]);
    mockGetPackPrompt.mockResolvedValueOnce('ONCOLOGY PROMPT V2\n\n---\n\nSAFETY');
    await fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));

    await waitFor(() =>
      expect(textarea().value).toBe('ONCOLOGY PROMPT V2\n\n---\n\nSAFETY'),
    );

    // Update manifest metadata (version / description / provided_prompts).
    mockListPacks.mockResolvedValueOnce([CUSTOM_ONCOLOGY_V2]);
    mockGetPackPrompt.mockResolvedValueOnce('ONCOLOGY PROMPT V3\n\n---\n\nSAFETY');
    await fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));

    await waitFor(() =>
      expect(screen.getByText('Updated user oncology pack')).toBeTruthy(),
    );
    expect(screen.getByText(/SOAP, Referral/)).toBeTruthy();
    await waitFor(() =>
      expect(textarea().value).toBe('ONCOLOGY PROMPT V3\n\n---\n\nSAFETY'),
    );

    // Remove the pack from disk → missing warning appears and editor falls back to default.
    mockListPacks.mockResolvedValueOnce([]);
    await fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));

    await waitFor(() =>
      expect(screen.getByText(/The selected specialty pack is missing or broken/)).toBeTruthy(),
    );
    await waitFor(() => expect(textarea().value).toBe('DEFAULT PROMPT (soap)'));
  });

  it('reloads when a user pack overrides a bundled pack with the same id (source flip)', async () => {
    const bundledFm: SpecialtyPackInfo = {
      id: 'family-medicine',
      name: 'Family Medicine',
      version: '1.0.0',
      description: 'Bundled FM',
      icon: null,
      source: 'bundled',
      provided_prompts: ['soap'],
    };
    const userFm: SpecialtyPackInfo = {
      ...bundledFm,
      name: 'My Family Medicine',
      description: 'User override FM',
      source: 'user',
    };

    mockState.specialty = 'family-medicine';
    mockListPacks.mockResolvedValueOnce([bundledFm]);
    mockGetPackPrompt.mockResolvedValueOnce('BUNDLED FM BODY\n\n---\n\nSAFETY');
    render(Prompts);

    await waitFor(() => expect(textarea().value).toBe('BUNDLED FM BODY\n\n---\n\nSAFETY'));

    mockListPacks.mockResolvedValueOnce([userFm]);
    mockGetPackPrompt.mockResolvedValueOnce('USER OVERRIDE FM BODY\n\n---\n\nSAFETY');
    window.dispatchEvent(new Event('focus'));

    await waitFor(() =>
      expect(textarea().value).toBe('USER OVERRIDE FM BODY\n\n---\n\nSAFETY'),
    );
    expect(screen.getByText('User override FM')).toBeTruthy();
  });

  it('never clobbers unsaved draft edits during a focus or manual pack refresh', async () => {
    mockState.specialty = 'custom-oncology';
    mockListPacks.mockResolvedValueOnce([CUSTOM_ONCOLOGY]);
    mockGetPackPrompt.mockResolvedValueOnce('ONCOLOGY PROMPT V1\n\n---\n\nSAFETY');
    render(Prompts);

    await waitFor(() =>
      expect(textarea().value).toBe('ONCOLOGY PROMPT V1\n\n---\n\nSAFETY'),
    );

    await fireEvent.input(textarea(), { target: { value: 'MY UNSAVED DRAFT' } });

    mockListPacks.mockResolvedValueOnce([CUSTOM_ONCOLOGY_V2]);
    mockGetPackPrompt.mockResolvedValueOnce('ONCOLOGY PROMPT V2\n\n---\n\nSAFETY');
    await fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));

    await waitFor(() =>
      expect(screen.getByText('Updated user oncology pack')).toBeTruthy(),
    );
    expect(textarea().value).toBe('MY UNSAVED DRAFT');
  });

  it('fences async races so a slow earlier listSpecialtyPacks response or error cannot overwrite a newer refresh', async () => {
    let resolveSlowMount!: (value: SpecialtyPackInfo[]) => void;
    mockListPacks.mockImplementationOnce(
      () => new Promise<SpecialtyPackInfo[]>((resolve) => { resolveSlowMount = resolve; }),
    );
    render(Prompts);
    await waitFor(() => expect(mockListPacks).toHaveBeenCalledTimes(1));

    // Newer manual refresh resolves immediately with CUSTOM_ONCOLOGY_V2.
    mockListPacks.mockResolvedValueOnce([CUSTOM_ONCOLOGY_V2]);
    await fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));

    const select = screen.getByLabelText('Specialty') as HTMLSelectElement;
    await waitFor(() =>
      expect(Array.from(select.options).map((o) => o.value)).toEqual(['', 'custom-oncology']),
    );
    expect(screen.getByText(/Oncology Custom — v2\.0\.0 \(user\)/)).toBeTruthy();

    // Now the stale initial load resolves late with an older list — must be ignored!
    resolveSlowMount([PSYCHIATRY]);
    await new Promise((r) => setTimeout(r, 20));
    expect(Array.from(select.options).map((o) => o.value)).toEqual(['', 'custom-oncology']);
    expect(screen.queryByText(/Psychiatry/)).toBeNull();

    // Also verify a stale rejection cannot overwrite a newer success with an error banner.
    let rejectSlowFocus!: (err: Error) => void;
    mockListPacks.mockImplementationOnce(
      () => new Promise<SpecialtyPackInfo[]>((_resolve, reject) => { rejectSlowFocus = reject; }),
    );
    window.dispatchEvent(new Event('focus'));
    await waitFor(() => expect(mockListPacks).toHaveBeenCalledTimes(3));

    mockListPacks.mockResolvedValueOnce([CUSTOM_ONCOLOGY_V2]);
    await fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));
    await waitFor(() => expect(mockListPacks).toHaveBeenCalledTimes(4));

    rejectSlowFocus(new Error('stale disk error'));
    await new Promise((r) => setTimeout(r, 20));
    expect(screen.queryByText(/Could not load specialty packs/)).toBeNull();
  });

  it('clears packsLoadError when a subsequent Refresh succeeds', async () => {
    mockListPacks.mockRejectedValueOnce(new Error('Disk temporarily unreadable'));
    render(Prompts);

    await waitFor(() =>
      expect(screen.getByText(/Could not load specialty packs:.*Disk temporarily unreadable/)).toBeTruthy(),
    );

    mockListPacks.mockResolvedValueOnce([CUSTOM_ONCOLOGY]);
    await fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));

    await waitFor(() =>
      expect(screen.queryByText(/Could not load specialty packs/)).toBeNull(),
    );
    const select = screen.getByLabelText('Specialty') as HTMLSelectElement;
    expect(Array.from(select.options).map((o) => o.value)).toEqual(['', 'custom-oncology']);
  });

  it('re-scans packs immediately when saving a newly selected specialty fails (e.g. removed on disk)', async () => {
    mockListPacks.mockResolvedValueOnce([CUSTOM_ONCOLOGY]);
    render(Prompts);

    const select = screen.getByLabelText('Specialty') as HTMLSelectElement;
    await waitFor(() =>
      expect(Array.from(select.options).map((o) => o.value)).toEqual(['', 'custom-oncology']),
    );

    mockUpdateField.mockRejectedValueOnce(new Error('Unknown specialty pack "custom-oncology"'));
    mockListPacks.mockResolvedValueOnce([]);
    await fireEvent.change(select, { target: { value: 'custom-oncology' } });

    await waitFor(() =>
      expect(vi.mocked(toasts.error)).toHaveBeenCalledWith(
        expect.stringContaining('Could not save the specialty'),
      ),
    );
    await waitFor(() =>
      expect(Array.from(select.options).map((o) => o.value)).toEqual(['']),
    );
  });

  it('removes focus and visibilitychange listeners on unmount', async () => {
    mockListPacks.mockResolvedValue([PSYCHIATRY]);
    const view = render(Prompts);
    await waitFor(() => expect(mockListPacks).toHaveBeenCalledTimes(1));

    view.unmount();
    window.dispatchEvent(new Event('focus'));
    document.dispatchEvent(new Event('visibilitychange'));
    await new Promise((r) => setTimeout(r, 20));
    expect(mockListPacks).toHaveBeenCalledTimes(1);
  });
});
