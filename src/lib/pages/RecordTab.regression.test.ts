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
    selectedRecording: null,
    load: vi.fn(),
  },
  selectRecording: vi.fn(),
}));

vi.mock('../stores/generatedDrafts.svelte', () => ({
  generatedDrafts: {
    retrySaveRecording: (...args: unknown[]) => h.retrySaveRecording(...args),
  },
}));

vi.mock('../api/recordings', () => ({
  importAudioFile: vi.fn(),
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
    ocrTextDisplay: '',
    ocrLoading: false,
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
vi.mock('@tauri-apps/plugin-dialog', () => ({ open: vi.fn() }));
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
});
