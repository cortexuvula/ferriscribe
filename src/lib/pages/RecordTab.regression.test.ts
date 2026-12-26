// @vitest-environment jsdom
/**
 * Focused regression tests for RecordTab:
 * - P1-34: switching tabs (unmount + remount) preserves PipelineStatus
 *   (Cancel, Retry, SOAP actions, Retry Save Draft) via pipeline.state.current.recordingId.
 * - P1-35: pressing Space while paused stops the active recording instead of
 *   wiping patient context/OCR and attempting a duplicate start; pressing
 *   Space while audio.busy does not wipe context/OCR either.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup } from '@testing-library/svelte';

const h = vi.hoisted(() => ({
  audioState: { state: 'idle' as 'idle' | 'recording' | 'paused' | 'stopped', lastRecordingId: null as string | null, lastRecordingHealth: null },
  audioBusy: false,
  translationCaptureActive: false,
  startRecording: vi.fn(),
  stop: vi.fn(async (): Promise<string | null> => 'rec-1'),
  reset: vi.fn(),
  pipelineCurrent: null as null | {
    recordingId: string;
    stage: 'transcribing' | 'generating_soap' | 'completed' | 'cancelled' | 'failed' | 'draft_retained' | 'preservation_failed';
    error?: string;
    startedAt: number;
    finishedAt: number | null;
  },
  pipelineActive: {} as Record<string, { recordingId: string; stage: string }>,
  pipelineCancel: vi.fn(),
  pipelineRetry: vi.fn(),
  pipelineLaunch: vi.fn(),
  pipelineClearCurrent: vi.fn(),
  pipelineMarkDraftRetained: vi.fn(),
  selectRecording: vi.fn(async (_id: string) => {}),
  toastError: vi.fn(),
  toastSuccess: vi.fn(),
  toastAdd: vi.fn(),
  checkAudioLevels: vi.fn(async () => ({ rms: 0.2, is_silent: false })),
  clearOcr: vi.fn(),
  ocrLoading: false,
  ocrTextDisplay: '',
  selectedRecording: null as null | {
    id: string;
    metadata?: Record<string, unknown> | null;
  },
  dialogOpen: vi.fn(async () => null as string | null),
  importAudioFile: vi.fn(async () => 'rec-uploaded-99'),
  getRecording: vi.fn(async (_id: string): Promise<{
    id: string;
    soap_note: string;
    metadata: Record<string, unknown> | null;
  }> => ({
    id: 'rec-1',
    soap_note: 'Subjective: Follow-up visit.',
    metadata: null,
  })),
  retrySaveRecording: vi.fn(),
  autoGenerateSoap: false,
  generateSoap: vi.fn(async () => ({ outcome: 'applied' as const })),
  genStartGenerating: vi.fn(() => 42),
  genFinish: vi.fn(),
  genSetError: vi.fn(),
  genGenerating: false as false | 'soap',
}));

vi.mock('../stores/audio.svelte', () => ({
  audio: {
    get state() {
      return h.audioState;
    },
    get busy() {
      return h.audioBusy;
    },
    startRecording: (...args: unknown[]) => h.startRecording(...args),
    stop: () => h.stop(),
    reset: (...args: unknown[]) => h.reset(...args),
  },
}));

vi.mock('../stores/translation.svelte', () => ({
  translation: {
    get captureActive() {
      return h.translationCaptureActive;
    },
  },
}));

vi.mock('../stores/pipeline.svelte', () => ({
  pipeline: {
    state: {
      get current() {
        return h.pipelineCurrent;
      },
      get active() {
        return h.pipelineActive;
      },
    },
    isActive: (id: string) => {
      const stage = h.pipelineActive[id]?.stage ?? (h.pipelineCurrent?.recordingId === id ? h.pipelineCurrent.stage : undefined);
      return stage === 'transcribing' || stage === 'generating_soap';
    },
    cancel: (...args: unknown[]) => h.pipelineCancel(...args),
    retry: (...args: unknown[]) => h.pipelineRetry(...args),
    launch: (...args: unknown[]) => h.pipelineLaunch(...args),
    clearCurrent: (...args: unknown[]) => h.pipelineClearCurrent(...args),
    markDraftRetained: (...args: unknown[]) => h.pipelineMarkDraftRetained(...args),
  },
}));

vi.mock('../stores/recordings.svelte', () => ({
  recordings: {
    get selectedRecording() {
      return h.selectedRecording;
    },
    load: vi.fn(async () => {}),
  },
  selectRecording: (id: string) => h.selectRecording(id),
}));

vi.mock('../stores/generatedDrafts.svelte', () => ({
  generatedDrafts: {
    retrySaveRecording: (...args: unknown[]) => h.retrySaveRecording(...args),
  },
}));

vi.mock('../api/recordings', () => ({
  importAudioFile: (...args: unknown[]) => h.importAudioFile(...(args as [])),
  getRecording: (id: string) => h.getRecording(id),
}));

vi.mock('../api/audio', () => ({
  checkRecordingAudioLevels: (...args: unknown[]) => h.checkAudioLevels(...(args as [])),
}));

vi.mock('../stores/settings.svelte', () => ({
  settings: {
    state: {
      get auto_generate_soap() {
        return h.autoGenerateSoap;
      },
      icd_version: 'icd9',
      soap_notification_sound: false,
    },
  },
}));

vi.mock('../api/generation', () => ({
  generateSoap: (...args: unknown[]) => h.generateSoap(...(args as [])),
}));

vi.mock('../stores/icd9.svelte', () => ({
  icd9: {
    codeSet: new Set<string>(),
    descriptions: {},
    validationCache: null,
    ensureValidated: vi.fn(),
  },
}));

vi.mock('../stores/generation.svelte', () => ({
  generation: {
    state: {
      get generating() {
        return h.genGenerating;
      },
      progress: null,
    },
    startGenerating: (...args: unknown[]) => h.genStartGenerating(...(args as [])),
    finish: (...args: unknown[]) => h.genFinish(...(args as [])),
    setError: (...args: unknown[]) => h.genSetError(...(args as [])),
  },
}));

vi.mock('../stores/contextTemplates.svelte', () => ({
  contextTemplates: {
    templates: [],
    load: vi.fn(),
  },
}));

vi.mock('../stores/recordSidebar.svelte', () => ({
  recordSidebar: {
    open: true,
    width: 360,
    MIN_WIDTH: 240,
    MAX_WIDTH: 600,
    setOpen: vi.fn(),
    setWidth: vi.fn(),
  },
}));

vi.mock('../stores/toasts.svelte', () => ({
  toasts: {
    add: (...args: unknown[]) => h.toastAdd(...args),
    error: (...args: unknown[]) => h.toastError(...args),
    success: (...args: unknown[]) => h.toastSuccess(...args),
  },
}));

vi.mock('../composables/useOcr.svelte', () => ({
  useOcr: () => ({
    ocrFiles: [],
    get ocrTextDisplay() {
      return h.ocrTextDisplay;
    },
    get ocrLoading() {
      return h.ocrLoading;
    },
    handleOcrFilesSelected: vi.fn(),
    handleOcrTextChange: vi.fn(),
    handleRemoveOcrFile: vi.fn(),
    clearOcr: (...args: unknown[]) => h.clearOcr(...args),
  }),
}));

vi.mock('../api/backup', () => ({
  getBackupStatus: vi.fn(async () => ({})),
  isProtected: () => true,
}));

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn(async () => null) }));
vi.mock('@tauri-apps/plugin-dialog', () => ({ open: (...args: unknown[]) => h.dialogOpen(...(args as [])) }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock('@tauri-apps/api/webview', () => ({
  getCurrentWebview: () => ({
    onDragDropEvent: vi.fn(async () => () => {}),
  }),
}));

vi.mock('../components/RecordingHeader.svelte', async () => ({
  default: (await import('../../test/EmptyPeripheral.svelte')).default,
}));
vi.mock('../components/BackupSetupNudge.svelte', async () => ({
  default: (await import('../../test/EmptyPeripheral.svelte')).default,
}));
vi.mock('../components/OcrDropZone.svelte', async () => ({
  default: (await import('../../test/EmptyPeripheral.svelte')).default,
}));
vi.mock('../components/ConditionChips.svelte', async () => ({
  default: (await import('../../test/EmptyPeripheral.svelte')).default,
}));

import RecordTab from './RecordTab.svelte';

beforeEach(() => {
  vi.clearAllMocks();
  h.audioState = { state: 'idle', lastRecordingId: null, lastRecordingHealth: null };
  h.audioBusy = false;
  h.pipelineCurrent = null;
  h.pipelineActive = {};
  h.selectedRecording = null;
  h.ocrLoading = false;
  h.ocrTextDisplay = '';
  h.autoGenerateSoap = false;
  h.genGenerating = false;
  h.genStartGenerating.mockReturnValue(42);
  h.generateSoap.mockResolvedValue({ outcome: 'applied' });
  h.dialogOpen.mockResolvedValue(null);
  h.importAudioFile.mockResolvedValue('rec-uploaded-99');
  h.checkAudioLevels.mockResolvedValue({ rms: 0.2, is_silent: false });
});

afterEach(cleanup);

describe('RecordTab regressions (P1-34, P1-35)', () => {
  it('P1-34: preserves PipelineStatus (and Cancel/Retry wiring) after tab switch unmount + remount', async () => {
    h.pipelineCurrent = {
      recordingId: 'rec-active-42',
      stage: 'transcribing',
      startedAt: Date.now(),
      finishedAt: null,
    };

    // First mount, unmount (simulate leaving Record tab), and remount (returning).
    const first = render(RecordTab);
    expect(screen.getByText('Transcribing audio...')).toBeTruthy();
    first.unmount();

    render(RecordTab);
    expect(screen.getByText('Transcribing audio...')).toBeTruthy();

    const cancelBtn = screen.getByRole('button', { name: 'Cancel' });
    await fireEvent.click(cancelBtn);
    expect(h.pipelineCancel).toHaveBeenCalledWith('rec-active-42');
  });

  it('P1-34: remounting with a completed pipeline fetches SOAP and shows Copy / Regenerate', async () => {
    h.pipelineCurrent = {
      recordingId: 'rec-done-7',
      stage: 'completed',
      startedAt: Date.now() - 5000,
      finishedAt: Date.now(),
    };

    render(RecordTab);
    expect(screen.getByText('SOAP note ready')).toBeTruthy();
    await vi.waitFor(() => expect(h.getRecording).toHaveBeenCalledWith('rec-done-7'));
    expect(screen.getByRole('button', { name: /Copy SOAP/i })).toBeTruthy();
  });

  it('P1-35: pressing Space while paused stops recording without clearing context or OCR', async () => {
    h.audioState = { state: 'paused', lastRecordingId: null, lastRecordingHealth: null };
    render(RecordTab);

    // Populate patient context in the real sidebar textarea, then blur it so global Space runs.
    const conditions = document.querySelector('#rt-conditions') as HTMLTextAreaElement;
    expect(conditions).toBeTruthy();
    await fireEvent.input(conditions, { target: { value: 'Chest pain x2h, nitroglycerin given' } });
    conditions.blur();
    expect(conditions.value).toBe('Chest pain x2h, nitroglycerin given');

    await fireEvent.keyDown(window, { code: 'Space' });

    expect(h.stop).toHaveBeenCalledTimes(1);
    expect(h.startRecording).not.toHaveBeenCalled();
    expect(h.clearOcr).not.toHaveBeenCalled();
    expect(conditions.value).toBe('Chest pain x2h, nitroglycerin given');
  });

  it('P1-35: pressing Space while audio.busy does not wipe patient context/OCR or start recording', async () => {
    h.audioState = { state: 'idle', lastRecordingId: null, lastRecordingHealth: null };
    h.audioBusy = true;
    render(RecordTab);

    const conditions = document.querySelector('#rt-conditions') as HTMLTextAreaElement;
    expect(conditions).toBeTruthy();
    await fireEvent.input(conditions, { target: { value: 'Penicillin anaphylaxis' } });
    conditions.blur();

    await fireEvent.keyDown(window, { code: 'Space' });

    expect(h.startRecording).not.toHaveBeenCalled();
    expect(h.clearOcr).not.toHaveBeenCalled();
    expect(conditions.value).toBe('Penicillin anaphylaxis');
  });

  it('#12-1: uploading audio clears hydrated context from a previously-selected patient (no cross-patient PHI bleed)', async () => {
    h.selectedRecording = {
      id: 'rec-patient-A',
      metadata: {
        context: 'Patient A private note',
        patient_context: {
          medications: ['Metformin 500mg'],
          allergies: ['Penicillin'],
          conditions: ['Type 2 Diabetes'],
        },
      },
    };
    h.dialogOpen.mockResolvedValueOnce('/tmp/patient_b_visit.wav');
    h.importAudioFile.mockResolvedValueOnce('rec-patient-B');

    render(RecordTab);
    // Sidebar hydrated with Patient A's context on mount.
    expect((document.querySelector('#rt-conditions') as HTMLTextAreaElement).value).toBe('Type 2 Diabetes');

    await fireEvent.click(screen.getByRole('button', { name: /Upload Audio File/i }));
    await vi.waitFor(() => expect(h.pipelineLaunch).toHaveBeenCalledTimes(1));

    // Patient B's uploaded encounter must NOT inherit Patient A's hydrated context.
    expect(h.pipelineLaunch).toHaveBeenCalledWith('rec-patient-B', undefined, undefined, undefined);
    expect((document.querySelector('#rt-conditions') as HTMLTextAreaElement).value).toBe('');
  });

  it('#12-1: uploading audio preserves context explicitly typed for a fresh encounter', async () => {
    h.selectedRecording = null;
    h.dialogOpen.mockResolvedValueOnce('/tmp/fresh_visit.wav');
    h.importAudioFile.mockResolvedValueOnce('rec-fresh');

    render(RecordTab);
    const conditions = document.querySelector('#rt-conditions') as HTMLTextAreaElement;
    await fireEvent.input(conditions, { target: { value: 'Acute migraine' } });

    await fireEvent.click(screen.getByRole('button', { name: /Upload Audio File/i }));
    await vi.waitFor(() => expect(h.pipelineLaunch).toHaveBeenCalledTimes(1));

    expect(h.pipelineLaunch).toHaveBeenCalledWith(
      'rec-fresh',
      undefined,
      undefined,
      expect.objectContaining({ conditions: ['Acute migraine'] }),
    );
  });

  it('#12-1: unmounting while parked in waitForOcrSettled aborts stale pipeline launch', async () => {
    h.ocrLoading = true;
    h.audioState = { state: 'stopped', lastRecordingId: 'rec-ocr-wait', lastRecordingHealth: null };

    const view = render(RecordTab);
    await fireEvent.click(screen.getByRole('button', { name: /Process Recording/i }));
    // Unmount before OCR finishes.
    view.unmount();
    h.ocrLoading = false;
    await new Promise((r) => setTimeout(r, 250));

    expect(h.pipelineLaunch).not.toHaveBeenCalled();
  });

  it('#12-8: Process Recording button is disabled while audio.busy is true', () => {
    h.audioState = { state: 'stopped', lastRecordingId: 'rec-stopping', lastRecordingHealth: null };
    h.audioBusy = true;

    render(RecordTab);
    const btn = screen.getByRole('button', { name: /Saving recording/i }) as HTMLButtonElement;
    expect(btn.disabled).toBe(true);
  });

  it('translation capture guard: pressing Space while Translate is capturing does not wipe context or start recording', async () => {
    h.audioState = { state: 'idle', lastRecordingId: null, lastRecordingHealth: null };
    h.audioBusy = false;
    h.translationCaptureActive = true;

    try {
      render(RecordTab);
      const conditions = document.querySelector('#rt-conditions') as HTMLTextAreaElement;
      await fireEvent.input(conditions, { target: { value: 'Asthma' } });

      // Spacebar must not wipe patient context or invoke audio.startRecording.
      await fireEvent.keyDown(window, { code: 'Space' });
      expect(h.startRecording).not.toHaveBeenCalled();
      expect(h.pipelineClearCurrent).not.toHaveBeenCalled();
      expect(h.clearOcr).not.toHaveBeenCalled();
      expect(conditions.value).toBe('Asthma');
    } finally {
      h.translationCaptureActive = false;
    }
  });

  it('#22: handleRegenerateSoap passes runId/rid, handles Cancelled cleanly, and isolates getRecording errors', async () => {
    h.pipelineCurrent = {
      recordingId: 'rec-regen-1',
      stage: 'completed',
      startedAt: Date.now() - 1000,
      finishedAt: Date.now(),
    };
    h.genStartGenerating.mockReturnValueOnce(77);
    h.generateSoap.mockRejectedValueOnce({ kind: 'Cancelled', message: 'User cancelled' });

    render(RecordTab);
    await vi.waitFor(() => expect(screen.getByRole('button', { name: /Regenerate/i })).toBeTruthy());

    // 1. Cancelled error finishes cleanly with runId — never sets red error.
    await fireEvent.click(screen.getByRole('button', { name: /Regenerate/i }));
    await vi.waitFor(() => expect(h.genFinish).toHaveBeenCalledWith(77));
    expect(h.genSetError).not.toHaveBeenCalled();

    // 2. Real error finishes generation cleanly (does not leak into
    // generation.setError) and surfaces a visible toast on RecordTab (#27.2).
    h.genFinish.mockClear();
    h.toastError.mockClear();
    h.genStartGenerating.mockReturnValueOnce(88);
    h.generateSoap.mockRejectedValueOnce(new Error('LLM crashed'));
    await fireEvent.click(screen.getByRole('button', { name: /Regenerate/i }));
    await vi.waitFor(() => expect(h.genFinish).toHaveBeenCalledWith(88));
    expect(h.genSetError).not.toHaveBeenCalled();
    expect(h.toastError).toHaveBeenCalledWith(expect.stringContaining('Failed to regenerate SOAP note'));

    // 3. getRecording failure after applied SOAP does NOT call generation.setError.
    const errSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    try {
      h.genSetError.mockClear();
      h.genFinish.mockClear();
      h.genStartGenerating.mockReturnValueOnce(99);
      h.generateSoap.mockResolvedValueOnce({ outcome: 'applied' });
      h.getRecording.mockRejectedValueOnce(new Error('transient read error'));
      await fireEvent.click(screen.getByRole('button', { name: /Regenerate/i }));
      await vi.waitFor(() => expect(h.genFinish).toHaveBeenCalledWith(99));
      expect(h.genSetError).not.toHaveBeenCalled();
    } finally {
      errSpy.mockRestore();
    }
  });

  it('#23: auto-SOAP stop sets processLaunching so Process Recording during OCR wait does not double-launch', async () => {
    h.autoGenerateSoap = true;
    h.ocrLoading = true;
    h.audioState = { state: 'recording', lastRecordingId: 'rec-auto-1', lastRecordingHealth: null };
    h.stop.mockResolvedValueOnce('rec-auto-1');

    render(RecordTab);
    // Stop via Spacebar — auto_generate_soap kicks off maybeLaunchPipeline parked in waitForOcrSettled.
    await fireEvent.keyDown(window, { code: 'Space' });
    await vi.waitFor(() => expect(h.stop).toHaveBeenCalledTimes(1));

    // Switch audio state to stopped so Process Recording button is visible and click it mid-OCR wait.
    h.audioState = { state: 'stopped', lastRecordingId: 'rec-auto-1', lastRecordingHealth: null };
    await new Promise((r) => setTimeout(r, 20));
    const processBtn = screen.queryByRole('button', { name: /Process Recording/i });
    if (processBtn) {
      await fireEvent.click(processBtn);
    }

    // Finish OCR and let pipeline launch settle.
    h.ocrLoading = false;
    await vi.waitFor(() => expect(h.pipelineLaunch).toHaveBeenCalledTimes(1));
    await new Promise((r) => setTimeout(r, 250));
    expect(h.pipelineLaunch).toHaveBeenCalledTimes(1);
  });

  it('#23: handleUploadAudio blocks re-entry across open() and bails if live recording starts mid-picker', async () => {
    let resolvePicker!: (path: string | null) => void;
    h.dialogOpen.mockImplementationOnce(
      () => new Promise<string | null>((resolve) => { resolvePicker = resolve; }),
    );

    render(RecordTab);
    const uploadBtn = screen.getByRole('button', { name: /Upload Audio File/i });
    await fireEvent.click(uploadBtn);
    // Second click while picker is open must not open a second dialog.
    await fireEvent.click(uploadBtn);
    expect(h.dialogOpen).toHaveBeenCalledTimes(1);

    // Live recording starts while the OS file picker is open.
    h.audioState = { state: 'recording', lastRecordingId: null, lastRecordingHealth: null };
    resolvePicker('/tmp/late_upload.wav');
    await new Promise((r) => setTimeout(r, 20));

    expect(h.importAudioFile).not.toHaveBeenCalled();
    expect(h.pipelineLaunch).not.toHaveBeenCalled();
  });

  it('#27.1: aborts Process Recording, Retry, Regenerate, and silent-stop warning when notes + OCR exceed 50,000 chars', async () => {
    h.ocrTextDisplay = 'x'.repeat(50_001);

    // 1. Process Recording (maybeLaunchPipeline) aborts cleanly without launching.
    h.audioState = { state: 'stopped', lastRecordingId: 'rec-big-1', lastRecordingHealth: null };
    const first = render(RecordTab);
    await fireEvent.click(screen.getByRole('button', { name: /Process Recording/i }));
    await vi.waitFor(() => expect(h.toastError).toHaveBeenCalledWith(expect.stringContaining('50,000')));
    expect(h.pipelineLaunch).not.toHaveBeenCalled();
    first.unmount();

    // 2. Retry (handleRetry) aborts cleanly without calling pipeline.retry.
    h.toastError.mockClear();
    h.pipelineCurrent = {
      recordingId: 'rec-big-2',
      stage: 'failed',
      error: 'prior failure',
      startedAt: Date.now() - 1000,
      finishedAt: Date.now(),
    };
    const second = render(RecordTab);
    await fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    expect(h.toastError).toHaveBeenCalledWith(expect.stringContaining('50,000'));
    expect(h.pipelineRetry).not.toHaveBeenCalled();
    second.unmount();

    // 3. Regenerate (handleRegenerateSoap) aborts BEFORE generation.startGenerating.
    h.toastError.mockClear();
    h.pipelineCurrent = {
      recordingId: 'rec-big-3',
      stage: 'completed',
      startedAt: Date.now() - 1000,
      finishedAt: Date.now(),
    };
    const third = render(RecordTab);
    await fireEvent.click(screen.getByRole('button', { name: /Regenerate/i }));
    expect(h.toastError).toHaveBeenCalledWith(expect.stringContaining('50,000'));
    expect(h.genStartGenerating).not.toHaveBeenCalled();
    expect(h.generateSoap).not.toHaveBeenCalled();
    third.unmount();

    // 4. Silent stop (warnIfSilent) aborts without opening the silence dialog.
    h.toastError.mockClear();
    h.pipelineCurrent = null;
    h.autoGenerateSoap = false;
    h.audioState = { state: 'recording', lastRecordingId: null, lastRecordingHealth: null };
    h.stop.mockResolvedValueOnce('rec-big-silent');
    h.checkAudioLevels.mockResolvedValueOnce({ rms: 0, is_silent: true });
    render(RecordTab);
    await fireEvent.keyDown(window, { code: 'Space' });
    await vi.waitFor(() => expect(h.toastError).toHaveBeenCalledWith(expect.stringContaining('50,000')));
    expect(screen.queryByText('Silent recording detected')).toBeNull();
    expect(h.pipelineLaunch).not.toHaveBeenCalled();
  });

  it('#27.2: handleRegenerateSoap calls selectRecording when applied on selected recording, and Cmd+Enter is blocked while pipeline is active', async () => {
    // 1. Applied regeneration refreshes selectedRecording when ids match.
    h.selectedRecording = { id: 'rec-regen-sync', metadata: null };
    h.pipelineCurrent = {
      recordingId: 'rec-regen-sync',
      stage: 'completed',
      startedAt: Date.now() - 1000,
      finishedAt: Date.now(),
    };
    h.generateSoap.mockResolvedValueOnce({ outcome: 'applied' });
    const first = render(RecordTab);
    await fireEvent.click(screen.getByRole('button', { name: /Regenerate/i }));
    await vi.waitFor(() => expect(h.selectRecording).toHaveBeenCalledWith('rec-regen-sync'));
    first.unmount();

    // 2. Does NOT hijack selectedRecording when clinician switched to another patient.
    h.selectRecording.mockClear();
    h.selectedRecording = { id: 'rec-other-patient', metadata: null };
    h.generateSoap.mockResolvedValueOnce({ outcome: 'applied' });
    const second = render(RecordTab);
    await fireEvent.click(screen.getByRole('button', { name: /Regenerate/i }));
    await vi.waitFor(() => expect(h.toastSuccess).toHaveBeenCalledWith('SOAP note generated'));
    expect(h.selectRecording).not.toHaveBeenCalled();
    second.unmount();

    // 3. Cmd+Enter while pipeline is actively transcribing / generating_soap is ignored.
    h.generateSoap.mockClear();
    h.genStartGenerating.mockClear();
    h.pipelineCurrent = {
      recordingId: 'rec-active-cmd',
      stage: 'transcribing',
      startedAt: Date.now(),
      finishedAt: null,
    };
    h.pipelineActive = { 'rec-active-cmd': { recordingId: 'rec-active-cmd', stage: 'transcribing' } };
    render(RecordTab);
    await fireEvent.keyDown(window, { code: 'Enter', metaKey: true });
    expect(h.genStartGenerating).not.toHaveBeenCalled();
    expect(h.generateSoap).not.toHaveBeenCalled();
  });

  it('#27.7(a): terminal PipelineStatus offers New Encounter to dismiss and reach Upload Audio File again', async () => {
    for (const stage of ['completed', 'cancelled', 'failed', 'draft_retained', 'preservation_failed'] as const) {
      h.pipelineClearCurrent.mockClear();
      h.reset.mockClear();
      h.pipelineCurrent = {
        recordingId: `rec-term-${stage}`,
        stage,
        error: stage === 'failed' ? 'boom' : undefined,
        startedAt: Date.now() - 1000,
        finishedAt: Date.now(),
      };
      const view = render(RecordTab);
      const btn = screen.getByRole('button', { name: 'New Encounter' });
      await fireEvent.click(btn);
      expect(h.pipelineClearCurrent).toHaveBeenCalledTimes(1);
      expect(h.reset).toHaveBeenCalledTimes(1);
      view.unmount();
    }
  });

  it('#27.7(b): RecordingStateCards shows Process Recording even when auto_generate_soap is enabled (after offline/silence cancel)', async () => {
    h.autoGenerateSoap = true;
    h.pipelineCurrent = null;
    h.audioState = { state: 'stopped', lastRecordingId: 'rec-auto-cancelled', lastRecordingHealth: null };

    const view = render(RecordTab);
    const processBtn = screen.getByRole('button', { name: 'Process Recording' });
    expect(processBtn).toBeTruthy();
    await fireEvent.click(processBtn);
    await vi.waitFor(() =>
      expect(h.pipelineLaunch).toHaveBeenCalledWith('rec-auto-cancelled', undefined, undefined, undefined),
    );
    view.unmount();

    // Also verify imported file card shows both Process Recording and Upload Audio File when auto_generate_soap is true.
    h.pipelineLaunch.mockClear();
    h.audioState = { state: 'idle', lastRecordingId: null, lastRecordingHealth: null };
    h.dialogOpen.mockResolvedValueOnce('/tmp/offline_upload.wav');
    h.importAudioFile.mockResolvedValueOnce('rec-imported-offline');
    // Simulate offline cancel: pipelineLaunch is a mock no-op so pipelineCurrent stays null.
    render(RecordTab);
    await fireEvent.click(screen.getByRole('button', { name: /Upload Audio File/i }));
    await vi.waitFor(() => expect(screen.getByText('Audio File Imported')).toBeTruthy());
    await vi.waitFor(() => expect(screen.getByRole('button', { name: 'Process Recording' })).toBeTruthy());
    expect(screen.getByRole('button', { name: /Upload Audio File/i })).toBeTruthy();
  });

  it('#11-1 (Critical PHI bleed): remounting RecordTab with Patient A selected and Patient B owned never hydrates Patient A PHI or submits it to Process/Retry/Regenerate', async () => {
    h.selectedRecording = {
      id: 'rec-patient-A',
      metadata: {
        context: 'Patient A confidential note',
        patient_context: {
          medications: ['Warfarin 5mg'],
          allergies: ['Sulfa'],
          conditions: ['Atrial Fibrillation'],
        },
      },
    };
    h.getRecording.mockImplementation(async (id: string) => ({
      id,
      soap_note: id === 'rec-patient-B' ? 'Patient B SOAP' : 'Patient A SOAP',
      metadata:
        id === 'rec-patient-B'
          ? {
              context: 'Patient B visit note',
              patient_context: {
                medications: ['Ibuprofen 200mg'],
                allergies: [],
                conditions: ['Ankle sprain'],
              },
            }
          : null,
    }));

    // 1. Stopped Patient B encounter on RecordTab while Patient A is selected in RecordingsTab.
    h.audioState = { state: 'stopped', lastRecordingId: 'rec-patient-B', lastRecordingHealth: null };
    const v1 = render(RecordTab);
    // Must never hydrate Patient A's PHI; hydrates Patient B's own metadata instead.
    await vi.waitFor(() =>
      expect((document.querySelector('#rt-conditions') as HTMLTextAreaElement).value).toBe('Ankle sprain'),
    );
    expect((document.querySelector('#rt-conditions') as HTMLTextAreaElement).value).not.toContain('Atrial Fibrillation');

    await fireEvent.click(screen.getByRole('button', { name: /Process Recording/i }));
    await vi.waitFor(() => expect(h.pipelineLaunch).toHaveBeenCalledTimes(1));
    expect(h.pipelineLaunch).toHaveBeenCalledWith(
      'rec-patient-B',
      'Patient B visit note',
      undefined,
      expect.objectContaining({ medications: ['Ibuprofen 200mg'], conditions: ['Ankle sprain'] }),
    );
    v1.unmount();

    // 2. Failed Patient B pipeline on RecordTab while Patient A is selected -> Retry submits Patient B only.
    h.pipelineRetry.mockClear();
    h.audioState = { state: 'idle', lastRecordingId: null, lastRecordingHealth: null };
    h.pipelineCurrent = {
      recordingId: 'rec-patient-B',
      stage: 'failed',
      error: 'unexpected error',
      startedAt: Date.now() - 1000,
      finishedAt: Date.now(),
    };
    const v2 = render(RecordTab);
    await vi.waitFor(() =>
      expect((document.querySelector('#rt-conditions') as HTMLTextAreaElement).value).toBe('Ankle sprain'),
    );
    await fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    expect(h.pipelineRetry).toHaveBeenCalledWith(
      'rec-patient-B',
      'Patient B visit note',
      undefined,
      expect.objectContaining({ conditions: ['Ankle sprain'] }),
    );
    v2.unmount();

    // 3. Completed Patient B pipeline while Patient A is selected -> Regenerate submits Patient B only.
    h.generateSoap.mockClear();
    h.pipelineCurrent = {
      recordingId: 'rec-patient-B',
      stage: 'completed',
      startedAt: Date.now() - 1000,
      finishedAt: Date.now(),
    };
    render(RecordTab);
    await vi.waitFor(() =>
      expect((document.querySelector('#rt-conditions') as HTMLTextAreaElement).value).toBe('Ankle sprain'),
    );
    await fireEvent.click(screen.getByRole('button', { name: /Regenerate/i }));
    await vi.waitFor(() => expect(h.generateSoap).toHaveBeenCalledTimes(1));
    expect(h.generateSoap).toHaveBeenCalledWith(
      'rec-patient-B',
      undefined,
      'Patient B visit note',
      expect.objectContaining({ conditions: ['Ankle sprain'] }),
    );
  });

  it('#11-5: unmounting RecordTab mid-stop still runs auto_generate_soap and warns on silent recordings', async () => {
    // 1. Auto-SOAP launches even when clinician navigates away during audio.stop() drain.
    let resolveStop!: (id: string | null) => void;
    h.autoGenerateSoap = true;
    h.audioState = { state: 'recording', lastRecordingId: 'rec-mid-stop', lastRecordingHealth: null };
    h.stop.mockImplementationOnce(() => new Promise<string | null>((r) => { resolveStop = r; }));

    const view1 = render(RecordTab);
    const conditions = document.querySelector('#rt-conditions') as HTMLTextAreaElement;
    await fireEvent.input(conditions, { target: { value: 'Acute otitis media' } });
    conditions.blur();

    await fireEvent.keyDown(window, { code: 'Space' });
    expect(h.stop).toHaveBeenCalledTimes(1);
    view1.unmount();

    resolveStop('rec-mid-stop');
    await vi.waitFor(() => expect(h.pipelineLaunch).toHaveBeenCalledTimes(1));
    expect(h.pipelineLaunch).toHaveBeenCalledWith(
      'rec-mid-stop',
      undefined,
      undefined,
      expect.objectContaining({ conditions: ['Acute otitis media'] }),
    );

    // 2. Silent stop while unmounted still surfaces a warning toast (never silently dropped).
    h.toastAdd.mockClear();
    h.autoGenerateSoap = false;
    h.audioState = { state: 'recording', lastRecordingId: 'rec-silent-unmount', lastRecordingHealth: null };
    h.checkAudioLevels.mockResolvedValueOnce({ rms: 0, is_silent: true });
    h.stop.mockImplementationOnce(() => new Promise<string | null>((r) => { resolveStop = r; }));

    const view2 = render(RecordTab);
    await fireEvent.keyDown(window, { code: 'Space' });
    view2.unmount();

    resolveStop('rec-silent-unmount');
    await vi.waitFor(() =>
      expect(h.toastAdd).toHaveBeenCalledWith(
        expect.objectContaining({
          type: 'error',
          recordingId: 'rec-silent-unmount',
          message: expect.stringContaining('Silent recording detected'),
        }),
      ),
    );
  });

  it('#11-11: Space shortcut ignores key-repeat, modifier keys (Ctrl/Alt/Meta), focused links, and active pipelines', async () => {
    h.audioState = { state: 'idle', lastRecordingId: null, lastRecordingHealth: null };
    render(RecordTab);

    // Repeat event ignored.
    await fireEvent.keyDown(window, { code: 'Space', repeat: true });
    // Modifier combos ignored.
    await fireEvent.keyDown(window, { code: 'Space', ctrlKey: true });
    await fireEvent.keyDown(window, { code: 'Space', altKey: true });
    await fireEvent.keyDown(window, { code: 'Space', metaKey: true });
    // Link target ignored.
    const link = document.createElement('a');
    link.href = '#';
    document.body.appendChild(link);
    await fireEvent.keyDown(link, { code: 'Space', bubbles: true });
    link.remove();

    expect(h.startRecording).not.toHaveBeenCalled();

    // Active pipeline in flight: Space must NOT start a new recording or clearCurrent().
    h.audioState = { state: 'stopped', lastRecordingId: 'rec-running', lastRecordingHealth: null };
    h.pipelineCurrent = {
      recordingId: 'rec-running',
      stage: 'transcribing',
      startedAt: Date.now(),
      finishedAt: null,
    };
    await fireEvent.keyDown(window, { code: 'Space' });
    expect(h.startRecording).not.toHaveBeenCalled();
    expect(h.pipelineClearCurrent).not.toHaveBeenCalled();
  });
});
