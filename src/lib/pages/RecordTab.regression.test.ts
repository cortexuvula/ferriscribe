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
  stop: vi.fn(async () => 'rec-1'),
  reset: vi.fn(),
  pipelineCurrent: null as null | {
    recordingId: string;
    stage: 'transcribing' | 'generating_soap' | 'completed' | 'failed' | 'draft_retained' | 'preservation_failed';
    error?: string;
    startedAt: number;
    finishedAt: number | null;
  },
  pipelineCancel: vi.fn(),
  pipelineRetry: vi.fn(),
  pipelineLaunch: vi.fn(),
  pipelineClearCurrent: vi.fn(),
  clearOcr: vi.fn(),
  ocrLoading: false,
  ocrTextDisplay: '',
  selectedRecording: null as null | {
    id: string;
    metadata?: Record<string, unknown> | null;
  },
  dialogOpen: vi.fn(async () => null as string | null),
  importAudioFile: vi.fn(async () => 'rec-uploaded-99'),
  getRecording: vi.fn(async (_id: string) => ({
    id: 'rec-1',
    soap_note: 'Subjective: Follow-up visit.',
    metadata: null,
  })),
  retrySaveRecording: vi.fn(),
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
      active: {},
    },
    cancel: (...args: unknown[]) => h.pipelineCancel(...args),
    retry: (...args: unknown[]) => h.pipelineRetry(...args),
    launch: (...args: unknown[]) => h.pipelineLaunch(...args),
    clearCurrent: (...args: unknown[]) => h.pipelineClearCurrent(...args),
  },
}));

vi.mock('../stores/recordings.svelte', () => ({
  recordings: {
    get selectedRecording() {
      return h.selectedRecording;
    },
    load: vi.fn(async () => {}),
  },
  selectRecording: vi.fn(),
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
  checkRecordingAudioLevels: vi.fn(async () => ({ rms: 0.2, is_silent: false })),
}));

vi.mock('../stores/settings.svelte', () => ({
  settings: {
    state: {
      auto_generate_soap: false,
      icd_version: 'icd9',
      soap_notification_sound: false,
    },
  },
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
    state: { generating: false, progress: null },
    startGenerating: vi.fn(),
    finish: vi.fn(),
    setError: vi.fn(),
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
    add: vi.fn(),
    error: vi.fn(),
    success: vi.fn(),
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
  h.selectedRecording = null;
  h.ocrLoading = false;
  h.ocrTextDisplay = '';
  h.dialogOpen.mockResolvedValue(null);
  h.importAudioFile.mockResolvedValue('rec-uploaded-99');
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
});
