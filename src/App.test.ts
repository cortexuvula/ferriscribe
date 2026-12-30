// @vitest-environment jsdom
import { render, screen, fireEvent, waitFor, cleanup } from '@testing-library/svelte';
import { onDestroy } from 'svelte';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

const mockInvoke = vi.fn();
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args),
}));

const mockListen = vi.fn();
vi.mock('@tauri-apps/api/event', () => ({
  listen: (...args: unknown[]) => mockListen(...args),
}));

const mockOnOpenUrl = vi.fn();
vi.mock('@tauri-apps/plugin-deep-link', () => ({
  onOpenUrl: (...args: unknown[]) => mockOnOpenUrl(...args),
}));

vi.mock('@tauri-apps/plugin-process', () => ({
  exit: vi.fn(async () => {}),
}));

const mockGetSettings = vi.fn();
const mockSaveSettings = vi.fn();
const mockSetOnboardingStarted = vi.fn();
vi.mock('./lib/api/settings', async (original) => ({
  ...(await original<typeof import('./lib/api/settings')>()),
  getSettings: (...args: unknown[]) => mockGetSettings(...args),
  saveSettings: (...args: unknown[]) => mockSaveSettings(...args),
  setOnboardingStarted: (...args: unknown[]) => mockSetOnboardingStarted(...args),
}));

const mockStartAutoCheck = vi.fn();
const mockStopAutoCheck = vi.fn();
vi.mock('./lib/stores/updater.svelte', () => ({
  updater: {
    startAutoCheck: (...args: unknown[]) => mockStartAutoCheck(...args),
    stopAutoCheck: (...args: unknown[]) => mockStopAutoCheck(...args),
  },
}));

const mockStartBackgroundSync = vi.fn();
const mockStopBackgroundSync = vi.fn();
const mockRecordingsState = vi.hoisted(() => ({
  selectedRecording: null as {
    id: string;
    filename: string;
    created_at: string;
    patient_name?: string | null;
    soap_note?: string | null;
    referral?: string | null;
    letter?: string | null;
    peer_discussion?: string | null;
  } | null,
  lastSyncedAt: null,
  syncNow: vi.fn(),
  handleRemoteUpdate: vi.fn(),
  handleRetentionUpdated: vi.fn(),
}));
vi.mock('./lib/stores/recordings.svelte', () => ({
  recordings: mockRecordingsState,
  selectRecording: vi.fn(),
  startBackgroundSync: (...args: unknown[]) => mockStartBackgroundSync(...args),
  stopBackgroundSync: (...args: unknown[]) => mockStopBackgroundSync(...args),
}));

type EditParticipantSnapshot = { ready: boolean; failed?: boolean; message: string | null };
const mockEditState = vi.hoisted(() => {
  let value: EditParticipantSnapshot = { ready: true, failed: false, message: null };
  const subs = new Set<(v: EditParticipantSnapshot) => void>();
  return {
    get: () => value,
    set: (next: EditParticipantSnapshot) => {
      value = next;
      subs.forEach((cb) => cb(value));
    },
    subscribe: (cb: (v: EditParticipantSnapshot) => void) => {
      cb(value);
      subs.add(cb);
      return () => {
        subs.delete(cb);
      };
    },
  };
});
const mockEditStart = vi.fn(async () => {});
const mockEditStop = vi.fn();
vi.mock('./lib/stores/editParticipant', () => ({
  editParticipant: {
    subscribe: (cb: (v: EditParticipantSnapshot) => void) => mockEditState.subscribe(cb),
    start: () => mockEditStart(),
    stop: () => mockEditStop(),
  },
}));

const mockPipelineInit = vi.fn(async () => {});
const mockPipelineDestroy = vi.fn();
const mockPipelineIsActive = vi.fn((_id: string) => false);
const mockPipelineSetProgressStats = vi.fn();
const mockPipelineSetStatusText = vi.fn();
const mockPipelineState = vi.hoisted(() => ({ active: {} as Record<string, { stage: string }> }));
vi.mock('./lib/stores/pipeline.svelte', () => ({
  pipeline: {
    init: () => mockPipelineInit(),
    destroy: () => mockPipelineDestroy(),
    isActive: (id: string) => mockPipelineIsActive(id),
    setProgressStats: (...args: unknown[]) => mockPipelineSetProgressStats(...args),
    setStatusText: (...args: unknown[]) => mockPipelineSetStatusText(...args),
    state: mockPipelineState,
  },
}));

const mockAudioRehydrate = vi.fn(async () => {});
const mockAudioDestroy = vi.fn();
vi.mock('./lib/stores/audio.svelte', () => ({
  audio: {
    rehydrate: () => mockAudioRehydrate(),
    destroy: () => mockAudioDestroy(),
  },
}));

const mockIcd9Load = vi.fn();
const mockIcd9LoadDesc = vi.fn();
vi.mock('./lib/stores/icd9.svelte', () => ({
  icd9: {
    load: (...args: unknown[]) => mockIcd9Load(...args),
    loadDescriptions: (...args: unknown[]) => mockIcd9LoadDesc(...args),
  },
}));

const mockCaptureRegionOcr = vi.fn(async () => ({ status: 'cancelled', chars: 0 }));
vi.mock('./lib/api/screenshotOcr', () => ({
  captureRegionOcr: () => mockCaptureRegionOcr(),
  toastOcrFailure: vi.fn(),
  toastOcrOutcome: vi.fn(),
}));

const mockSubscribeContentSync = vi.fn(async () => {});
vi.mock('./lib/api/contentSync', () => ({
  subscribeContentSync: () => mockSubscribeContentSync(),
}));

const mockSubscribeUserDictionary = vi.fn(async () => {});
const mockListUserDict = vi.fn(async () => [] as string[]);
const mockAddUserDict = vi.fn(async () => true);
const mockRemoveUserDict = vi.fn(async () => true);
vi.mock('./lib/api/userDictionary', () => ({
  subscribeUserDictionary: () => mockSubscribeUserDictionary(),
  listUserDict: () => mockListUserDict(),
  addUserDict: () => mockAddUserDict(),
  removeUserDict: () => mockRemoveUserDict(),
}));

const mockUserDictRefresh = vi.fn(async () => [] as string[]);
vi.mock('./lib/stores/userDictionary.svelte', () => ({
  userDictionary: {
    refresh: () => mockUserDictRefresh(),
  },
}));

const mockSetMedicalEnabled = vi.fn();
const mockReloadUserWords = vi.fn(async () => {});
const mockSpellState = { ready: false };
vi.mock('./lib/components/rich_editor/spellcheck/spellchecker', () => ({
  getSpellchecker: () => ({
    get ready() {
      return mockSpellState.ready;
    },
    setMedicalEnabled: (...args: unknown[]) => mockSetMedicalEnabled(...args),
    reloadUserWords: () => mockReloadUserWords(),
  }),
}));

const mockRequestSpellcheckRescan = vi.fn();
vi.mock('./lib/components/rich_editor/spellcheck/spellcheck_extension', () => ({
  requestSpellcheckRescan: (...args: unknown[]) => mockRequestSpellcheckRescan(...args),
}));

function makeStub(testId: string, label = testId) {
  return function Stub(anchor: Node) {
    const el = document.createElement('div');
    el.dataset.testid = testId;
    el.textContent = label;
    anchor.parentNode?.insertBefore(el, anchor);
    onDestroy(() => el.remove());
  };
}

const sidebarControl = vi.hoisted(() => ({
  setActiveTab: null as ((tab: string) => void) | null,
}));

vi.mock('./lib/components/Sidebar.svelte', () => ({
  default: function SidebarStub(anchor: Node, props: { activeTab?: string }) {
    const el = document.createElement('div');
    el.dataset.testid = 'sidebar';
    el.textContent = 'sidebar';
    sidebarControl.setActiveTab = (tab: string) => {
      props.activeTab = tab;
    };
    anchor.parentNode?.insertBefore(el, anchor);
    onDestroy(() => {
      sidebarControl.setActiveTab = null;
      el.remove();
    });
  },
}));
vi.mock('./lib/components/StatusBar.svelte', () => ({ default: makeStub('statusbar') }));
vi.mock('./lib/components/UpdateBanner.svelte', () => ({ default: makeStub('update-banner') }));
vi.mock('./lib/dialogs/SettingsDialog.svelte', () => ({ default: makeStub('settings-dialog') }));
vi.mock('./lib/components/EndpointOfflineDialog.svelte', () => ({ default: makeStub('offline-dialog') }));
vi.mock('./lib/components/RsvpReader.svelte', () => ({ default: makeStub('rsvp-reader') }));
vi.mock('./lib/components/RsvpSectionPicker.svelte', () => ({ default: makeStub('rsvp-picker') }));
vi.mock('./lib/pages/RecordTab.svelte', () => ({ default: makeStub('record-tab') }));
vi.mock('./lib/pages/RecordingsTab.svelte', () => ({ default: makeStub('recordings-tab') }));
vi.mock('./lib/pages/GenerateTab.svelte', () => ({ default: makeStub('generate-tab') }));
vi.mock('./lib/pages/LetterWriterTab.svelte', () => ({ default: makeStub('letter-tab') }));
vi.mock('./lib/pages/ChatTab.svelte', () => ({ default: makeStub('chat-tab') }));
vi.mock('./lib/pages/TranslateTab.svelte', () => ({ default: makeStub('translate-tab') }));
vi.mock('./lib/pages/EditorTab.svelte', () => ({ default: makeStub('editor-tab') }));
vi.mock('./lib/components/ToastContainer.svelte', () => ({ default: makeStub('toast-container') }));
vi.mock('./lib/components/ConfirmHost.svelte', () => ({ default: makeStub('confirm-host') }));
vi.mock('./lib/components/OnboardingWizard.svelte', () => ({
  default: makeStub('onboarding-wizard', 'Onboarding Wizard'),
}));

import App from './App.svelte';
import { settings } from './lib/stores/settings.svelte';
import { generation } from './lib/stores/generation.svelte';
import { providerBusy } from './lib/stores/providerBusy.svelte';
import { rsvp } from './lib/stores/rsvp.svelte';
import { letterWriter } from './lib/stores/letterWriter.svelte';

const baseConfig = JSON.parse(JSON.stringify(settings.state));

beforeEach(() => {
  vi.clearAllMocks();
  mockPipelineIsActive.mockReturnValue(false);
  mockPipelineState.active = {};
  providerBusy.reset();
  mockSpellState.ready = false;
  mockRecordingsState.selectedRecording = null;
  generation.finish();
  mockEditState.set({ ready: true, failed: false, message: null });
  rsvp.closeAll();
  letterWriter.handleClearAll();
  settings.loaded = false;
  settings.loadError = false;
  mockInvoke.mockImplementation(async (cmd: string) => {
    if (cmd === 'get_database_recovery_state') return null;
    if (cmd === 'get_fatal_error') return null;
    return null;
  });
  mockListen.mockResolvedValue(() => {});
  mockOnOpenUrl.mockResolvedValue(() => {});
  mockSaveSettings.mockResolvedValue(undefined);
});

afterEach(cleanup);

describe('App.svelte first-boot gating & privacy timing', () => {
  it('records global busy events per provider and unregisters the listener on unmount', async () => {
    const listeners = new Map<string, (event: { payload: unknown }) => void>();
    const unlistenBusy = vi.fn(() => { listeners.delete('ai-server-busy'); });
    mockListen.mockImplementation(async (name: string, callback: (event: { payload: unknown }) => void) => {
      listeners.set(name, callback);
      return name === 'ai-server-busy' ? unlistenBusy : () => { listeners.delete(name); };
    });
    mockGetSettings.mockResolvedValue({ ...baseConfig, tos_accepted_at: '2026-12-13', onboarding_completed: true });
    const { unmount } = render(App);
    await waitFor(() => expect(listeners.has('ai-server-busy')).toBe(true));
    const busy = listeners.get('ai-server-busy')!;
    busy({ payload: { provider: ' Ollama ', kind: 'busy_retry' } });
    busy({ payload: { provider: 'OLLAMA', kind: 'slow_start' } });
    expect(providerBusy.hasHint('ollama')).toBe(true);
    expect(providerBusy.hasHint('omlx')).toBe(false);
    expect(providerBusy.entries[0]).toMatchObject({ count: 2, kind: 'slow_start' });
    providerBusy.dismiss('ollama');
    busy({ payload: { provider: 'ollama', kind: 'header_timeout' } });
    expect(providerBusy.hasHint('ollama')).toBe(false);

    unmount();
    expect(unlistenBusy).toHaveBeenCalledOnce();
    expect(listeners.has('ai-server-busy')).toBe(false);
    busy({ payload: { provider: 'omlx', kind: 'busy_retry' } });
    expect(providerBusy.hasHint('omlx')).toBe(false);
  });

  it('routes waiting generation events to SOAP pipelines and standalone generation, then clears wait text', async () => {
    const listeners = new Map<string, (event: { payload: unknown }) => void>();
    mockListen.mockImplementation(async (name: string, callback: (event: { payload: unknown }) => void) => {
      listeners.set(name, callback);
      return () => { listeners.delete(name); };
    });
    mockGetSettings.mockResolvedValue({ ...baseConfig, tos_accepted_at: '2026-12-13', onboarding_completed: true });
    mockPipelineIsActive.mockImplementation((id: string) => id === 'rec-pipeline');
    mockPipelineState.active['rec-pipeline'] = { stage: 'generating_soap' };
    render(App);
    await waitFor(() => expect(listeners.has('generation-progress')).toBe(true));
    const progress = listeners.get('generation-progress')!;

    progress({ payload: { type: 'soap', recording_id: 'rec-pipeline', status: 'waiting — AI server busy (retry 1)' } });
    expect(mockPipelineSetStatusText).toHaveBeenLastCalledWith('rec-pipeline', 'Waiting — AI server busy (retry 1)');
    expect(mockPipelineSetProgressStats).toHaveBeenLastCalledWith('rec-pipeline', null);
    expect(generation.state.progressStatus).toBeNull();

    // Accept the brief's doc_type shape as well as Rust's serialized type.
    generation.startGenerating('soap', 'rec-pipeline');
    progress({ payload: { doc_type: 'soap', recording_id: 'rec-pipeline', status: 'waiting for AI server…' } });
    expect(mockPipelineSetStatusText).toHaveBeenLastCalledWith('rec-pipeline', 'Waiting for AI server…');
    expect(generation.state.progressStatus).toBe('Waiting for AI server…');
    expect(generation.state.progress).toBeNull();

    for (const status of ['thinking (12 tokens)', 'generating', 'completed', 'error']) {
      progress({ payload: { type: 'soap', recording_id: 'rec-pipeline', status } });
      expect(mockPipelineSetStatusText).toHaveBeenLastCalledWith('rec-pipeline', null);
    }

    progress({ payload: { recording_id: 'rec-pipeline', status: 'waiting for AI server…' } });
    expect(mockPipelineSetStatusText).toHaveBeenLastCalledWith('rec-pipeline', 'Waiting for AI server…');
    mockPipelineSetStatusText.mockClear();
    mockPipelineSetProgressStats.mockClear();

    generation.startGenerating('letter', 'rec-standalone');
    progress({ payload: { doc_type: 'letter', recording_id: 'rec-standalone', status: 'waiting for AI server…' } });
    expect(generation.state.progressStatus).toBe('Waiting for AI server…');
    expect(mockPipelineSetStatusText).not.toHaveBeenCalled();
    progress({ payload: { type: 'referral', recording_id: 'rec-pipeline', status: 'waiting — AI server busy (retry 2)' } });
    expect(mockPipelineSetStatusText).not.toHaveBeenCalled();
    expect(mockPipelineSetProgressStats).not.toHaveBeenCalled();
    expect(generation.state.progressStatus).toBe('Waiting for AI server…');

    progress({ payload: { doc_type: 'letter', recording_id: 'rec-standalone', status: 'streaming', tokens_generated: 20, elapsed_ms: 1000 } });
    expect(generation.state.progressStatus).toBe('Letter: streaming');
    expect(generation.state.progress).toEqual({ tokens: 20, elapsed_ms: 1000, tokens_per_second: 20 });
  });

  it('blocks updater, background sync, editor participant, and OCR shortcut before ToS + Onboarding complete', async () => {
    mockGetSettings.mockResolvedValue({
      ...baseConfig,
      tos_accepted_at: null,
      onboarding_completed: false,
      auto_update_check: true,
      sync_content: true,
    });

    render(App);

    await screen.findByRole('dialog', { name: /Terms of Service/i });

    // Root ToastContainer and ConfirmHost remain mounted during gates.
    expect(screen.getByTestId('toast-container')).toBeTruthy();
    expect(screen.getByTestId('confirm-host')).toBeTruthy();

    // Nothing phones home or initializes background subsystems pre-ToS.
    expect(mockStartAutoCheck).not.toHaveBeenCalled();
    expect(mockStartBackgroundSync).not.toHaveBeenCalled();
    expect(mockEditStart).not.toHaveBeenCalled();
    expect(mockPipelineInit).not.toHaveBeenCalled();
    expect(mockSubscribeContentSync).not.toHaveBeenCalled();

    // Global Cmd/Ctrl+Alt+O shortcut is inactive while gated.
    await fireEvent.keyDown(window, { metaKey: true, altKey: true, code: 'KeyO' });
    expect(mockCaptureRegionOcr).not.toHaveBeenCalled();
  });

  it('keeps TermsGate mounted until save confirms so Saving… and save errors stay visible', async () => {
    mockGetSettings.mockResolvedValue({
      ...baseConfig,
      tos_accepted_at: null,
      onboarding_completed: false,
    });

    let rejectSave!: (err: Error) => void;
    mockSaveSettings.mockReturnValueOnce(
      new Promise<void>((_resolve, reject) => {
        rejectSave = reject;
      }),
    );

    render(App);
    const acceptBtn = await screen.findByRole('button', { name: /accept the Terms of Service/i });
    await fireEvent.click(acceptBtn);

    // Even though settings.state.tos_accepted_at updated optimistically,
    // committedState is still null so TermsGate stays mounted showing Saving…
    expect(acceptBtn.textContent).toContain('Saving…');
    expect(screen.queryByTestId('onboarding-wizard')).toBeNull();

    // On failure, TermsGate stays mounted with the inline error banner intact.
    rejectSave(new Error('save rejected'));
    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('save rejected');

    // Retry succeeds -> transitions to OnboardingWizard, still without firing updater.
    mockSaveSettings.mockResolvedValueOnce(undefined);
    await fireEvent.click(acceptBtn);
    await screen.findByTestId('onboarding-wizard');
    expect(mockStartAutoCheck).not.toHaveBeenCalled();
  });

  it('does not initialize runtime on settings.load() failure and initializes after retry succeeds', async () => {
    mockGetSettings.mockRejectedValueOnce(new Error('corrupt config'));

    render(App);

    await screen.findByRole('heading', { name: /Couldn't load your settings/i });
    expect(mockStartAutoCheck).not.toHaveBeenCalled();
    expect(mockPipelineInit).not.toHaveBeenCalled();
    expect(mockEditStart).not.toHaveBeenCalled();

    // Retry succeeds with an already-onboarded returning user -> runtime starts!
    mockGetSettings.mockResolvedValueOnce({
      ...baseConfig,
      tos_accepted_at: '2026-08-28T17:00:00.000Z',
      onboarding_completed: true,
      auto_update_check: true,
      sync_content: true,
    });

    await fireEvent.click(screen.getByRole('button', { name: /Try again/i }));

    await screen.findByTestId('record-tab');
    await waitFor(() => expect(mockStartAutoCheck).toHaveBeenCalledTimes(1));
    expect(mockStartBackgroundSync).toHaveBeenCalledTimes(1);
    expect(mockEditStart).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(mockPipelineInit).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(mockSubscribeContentSync).toHaveBeenCalledTimes(1));

    // Global Cmd/Ctrl+Alt+O shortcut now works inside the app shell.
    await fireEvent.keyDown(window, { metaKey: true, altKey: true, code: 'KeyO' });
    expect(mockCaptureRegionOcr).toHaveBeenCalledTimes(1);
  });

  it('keeps OnboardingWizard mounted until onboarding_completed persists (committedState gate)', async () => {
    mockGetSettings.mockResolvedValue({
      ...baseConfig,
      tos_accepted_at: '2026-08-28T17:00:00.000Z',
      onboarding_completed: false,
    });

    render(App);
    await screen.findByTestId('onboarding-wizard');

    let releaseSave!: () => void;
    mockSaveSettings.mockReturnValueOnce(
      new Promise<void>((resolve) => {
        releaseSave = resolve;
      }),
    );

    const savePromise = settings.updateField('onboarding_completed', true);
    await Promise.resolve();

    // Optimistic state is true, but committedState is still false -> wizard stays mounted.
    expect(settings.state.onboarding_completed).toBe(true);
    expect(screen.getByTestId('onboarding-wizard')).toBeTruthy();
    expect(screen.queryByTestId('record-tab')).toBeNull();
    expect(mockStartAutoCheck).not.toHaveBeenCalled();

    releaseSave();
    await savePromise;

    await screen.findByTestId('record-tab');
    await waitFor(() => expect(mockStartAutoCheck).toHaveBeenCalledTimes(1));
  });

  it('respects recovery > fatal error precedence before loading settings', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'get_database_recovery_state') return 'keychain missing';
      return null;
    });

    render(App);

    const dialog = await screen.findByRole('dialog', { name: /Encrypted database, missing access key/i });
    expect(dialog.getAttribute('aria-modal')).toBe('true');
    expect(mockGetSettings).not.toHaveBeenCalled();
    expect(mockStartAutoCheck).not.toHaveBeenCalled();
  });

  it('renders FatalErrorDialog with dialog semantics when fatal error is set', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'get_database_recovery_state') return null;
      if (cmd === 'get_fatal_error') return 'migration failed';
      return null;
    });

    render(App);

    const dialog = await screen.findByRole('dialog', { name: /FerriScribe couldn't start/i });
    expect(dialog.getAttribute('aria-modal')).toBe('true');
    expect(mockGetSettings).not.toHaveBeenCalled();
  });

  it('renders RestoreWizard in standalone mode when get_restore_mode_state is true without loading settings', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'get_restore_mode_state') return true;
      return null;
    });

    render(App);

    expect(await screen.findByTestId('restore-source-folder')).toBeTruthy();
    expect(mockGetSettings).not.toHaveBeenCalled();
    expect(mockStartAutoCheck).not.toHaveBeenCalled();
  });

  it('starts editParticipant during onboarding (after ToS) so Welcome → Restore Mode succeeds without starting other subsystems', async () => {
    mockGetSettings.mockResolvedValue({
      ...baseConfig,
      tos_accepted_at: '2026-12-13T10:00:00.000Z',
      onboarding_completed: false,
      auto_update_check: true,
      sync_content: true,
    });

    render(App);
    await screen.findByTestId('onboarding-wizard');

    // Edit participant MUST be started during onboarding so prepare_restart succeeds.
    await waitFor(() => expect(mockEditStart).toHaveBeenCalledTimes(1));

    // All other subsystems MUST remain inactive during onboarding.
    expect(mockStartAutoCheck).not.toHaveBeenCalled();
    expect(mockStartBackgroundSync).not.toHaveBeenCalled();
    expect(mockPipelineInit).not.toHaveBeenCalled();
    expect(mockSubscribeContentSync).not.toHaveBeenCalled();
  });

  it('P2-28: stops background sync on disable, appReady=false, and unmount without resetting on unrelated edits', async () => {
    mockGetSettings.mockResolvedValue({
      ...baseConfig,
      tos_accepted_at: '2026-12-13T10:00:00.000Z',
      onboarding_completed: true,
      sync_content: true,
      theme: 'dark',
    });

    const { unmount } = render(App);
    await screen.findByTestId('record-tab');
    await waitFor(() => expect(mockStartBackgroundSync).toHaveBeenCalledTimes(1));
    expect(mockStopBackgroundSync).not.toHaveBeenCalled();

    // Unrelated setting edit (theme) must NOT restart or stop the 5-min timer.
    await settings.updateField('theme', 'light');
    expect(mockStartBackgroundSync).toHaveBeenCalledTimes(1);
    expect(mockStopBackgroundSync).not.toHaveBeenCalled();

    // Disabling sync_content must stop background sync.
    await settings.updateField('sync_content', false);
    await waitFor(() => expect(mockStopBackgroundSync).toHaveBeenCalledTimes(1));

    // Re-enabling starts it again.
    await settings.updateField('sync_content', true);
    await waitFor(() => expect(mockStartBackgroundSync).toHaveBeenCalledTimes(2));

    // Reopening Setup Wizard (appReady -> false) must stop background sync.
    await settings.updateField('onboarding_completed', false);
    await waitFor(() => expect(mockStopBackgroundSync).toHaveBeenCalledTimes(2));

    // Completing onboarding again restarts it, and unmounting App stops it.
    await settings.updateField('onboarding_completed', true);
    await waitFor(() => expect(mockStartBackgroundSync).toHaveBeenCalledTimes(3));

    unmount();
    expect(mockStopBackgroundSync).toHaveBeenCalledTimes(3);
  });

  it('does not trigger spellcheck rescans on unrelated settings edits and rescans once on medical_dict_enabled toggle', async () => {
    mockGetSettings.mockResolvedValue({
      ...baseConfig,
      tos_accepted_at: '2026-12-13T10:00:00.000Z',
      onboarding_completed: true,
      medical_dict_enabled: true,
      theme: 'dark',
    });

    render(App);
    await screen.findByTestId('record-tab');
    await waitFor(() => expect(mockSetMedicalEnabled).toHaveBeenCalledWith(true));
    // Default `true` on initial boot skips redundant rescan.
    expect(mockRequestSpellcheckRescan).not.toHaveBeenCalled();

    mockSetMedicalEnabled.mockClear();
    mockRequestSpellcheckRescan.mockClear();

    // Unrelated settings edits must NOT trigger setMedicalEnabled or requestSpellcheckRescan.
    await settings.updateField('theme', 'light');
    await settings.updateField('rsvp_wpm', 420);
    expect(mockSetMedicalEnabled).not.toHaveBeenCalled();
    expect(mockRequestSpellcheckRescan).not.toHaveBeenCalled();

    // Toggling medical_dict_enabled fires setMedicalEnabled + requestSpellcheckRescan exactly ONCE.
    await settings.updateField('medical_dict_enabled', false);
    await waitFor(() => expect(mockSetMedicalEnabled).toHaveBeenCalledTimes(1));
    expect(mockSetMedicalEnabled).toHaveBeenCalledWith(false);
    expect(mockRequestSpellcheckRescan).toHaveBeenCalledTimes(1);
  });

  it('debounces user-dictionary-changed SSE bursts and skips rescan when spellchecker is not ready', async () => {
    vi.useFakeTimers();
    try {
      const listeners = new Map<string, () => void>();
      mockListen.mockImplementation(async (event: string, cb: () => void) => {
        listeners.set(event, cb);
        return () => {
          listeners.delete(event);
        };
      });
      mockGetSettings.mockResolvedValue({
        ...baseConfig,
        tos_accepted_at: '2026-12-13T10:00:00.000Z',
        onboarding_completed: true,
      });

      render(App);
      await vi.waitFor(() => expect(listeners.has('user-dictionary-changed')).toBe(true));

      const emitDictChanged = listeners.get('user-dictionary-changed')!;
      // Burst of 5 SSE events within 300 ms collapses into 1 refresh.
      emitDictChanged();
      emitDictChanged();
      emitDictChanged();
      emitDictChanged();
      emitDictChanged();
      expect(mockUserDictRefresh).not.toHaveBeenCalled();

      await vi.advanceTimersByTimeAsync(310);
      expect(mockUserDictRefresh).toHaveBeenCalledTimes(1);
      // Spellchecker not ready yet -> no eager reloadUserWords or rescan.
      expect(mockReloadUserWords).not.toHaveBeenCalled();
      expect(mockRequestSpellcheckRescan).not.toHaveBeenCalled();

      // Once spellchecker is ready, debounced refresh triggers a single rescan.
      mockSpellState.ready = true;
      emitDictChanged();
      emitDictChanged();
      await vi.advanceTimersByTimeAsync(310);
      expect(mockUserDictRefresh).toHaveBeenCalledTimes(2);
      expect(mockRequestSpellcheckRescan).toHaveBeenCalledTimes(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it('P1 #16: Cmd/Ctrl+Shift+R on LetterWriterTab opens RSVP on letterWriter.output and never falls through to an unrelated SOAP note', async () => {
    mockGetSettings.mockResolvedValue({
      ...baseConfig,
      tos_accepted_at: '2026-12-13T10:00:00.000Z',
      onboarding_completed: true,
    });
    mockRecordingsState.selectedRecording = {
      id: 'rec-unrelated',
      filename: 'rec-unrelated.wav',
      created_at: '2026-12-13T10:00:00.000Z',
      patient_name: 'Unrelated Patient',
      soap_note: 'UNRELATED PATIENT SOAP NOTE',
      letter: null,
    };

    const openSoapSpy = vi.spyOn(rsvp, 'openSoap');
    const openGenericSpy = vi.spyOn(rsvp, 'openGeneric');

    render(App);
    await screen.findByTestId('record-tab');
    await waitFor(() => expect(sidebarControl.setActiveTab).not.toBeNull());

    // Switch to Letter Writer tab with empty output -> shortcut must no-op (NOT open unrelated SOAP).
    sidebarControl.setActiveTab!('letter_writer');
    await screen.findByTestId('letter-tab');

    await fireEvent.keyDown(window, { metaKey: true, shiftKey: true, key: 'R' });
    expect(openSoapSpy).not.toHaveBeenCalled();
    expect(openGenericSpy).not.toHaveBeenCalled();
    expect(rsvp.state.reader.open).toBe(false);

    // Populate letterWriter.output -> shortcut opens RSVP on letterWriter.output with kind 'letter'.
    letterWriter.output = 'Dear Dr. Rivera, regarding the consultation.';
    await fireEvent.keyDown(window, { metaKey: true, shiftKey: true, key: 'R' });
    expect(openSoapSpy).not.toHaveBeenCalled();
    expect(openGenericSpy).toHaveBeenCalledWith(
      'Dear Dr. Rivera, regarding the consultation.',
      'letter',
    );
    expect(rsvp.state.reader.open).toBe(true);
  });

  it('routes generation-progress SOAP stats to active pipelines without cross-contaminating standalone generation', async () => {
    const listeners = new Map<string, (event: { payload: unknown }) => void>();
    mockListen.mockImplementation(async (event: string, cb: (event: { payload: unknown }) => void) => {
      listeners.set(event, cb);
      return () => {
        listeners.delete(event);
      };
    });
    mockGetSettings.mockResolvedValue({
      ...baseConfig,
      tos_accepted_at: '2026-12-13T10:00:00.000Z',
      onboarding_completed: true,
    });
    mockPipelineIsActive.mockImplementation((id: string) => id === 'rec-pipeline');

    render(App);
    await waitFor(() => expect(listeners.has('generation-progress')).toBe(true));
    const emitProgress = listeners.get('generation-progress')!;

    const pipelineStats = { tokens: 64, elapsed_ms: 2000, tokens_per_second: 32.0 };
    const standaloneStats = { tokens: 99, elapsed_ms: 3000, tokens_per_second: 33.0 };

    // Pipeline SOAP progress arrives while standalone generation is idle -> routed to pipeline only.
    emitProgress({
      payload: {
        type: 'soap',
        status: 'generating',
        recording_id: 'rec-pipeline',
        progress: pipelineStats,
      },
    });
    expect(mockPipelineSetProgressStats).toHaveBeenCalledWith('rec-pipeline', pipelineStats);
    expect(generation.state.progress).toBeNull();
    expect(generation.state.progressStatus).toBeNull();

    // Non-SOAP progress for the same recording must NOT touch pipeline SOAP stats.
    mockPipelineSetProgressStats.mockClear();
    emitProgress({
      payload: {
        type: 'referral',
        status: 'generating',
        recording_id: 'rec-pipeline',
        progress: standaloneStats,
      },
    });
    expect(mockPipelineSetProgressStats).not.toHaveBeenCalled();

    // Standalone GenerateTab run for another recording stays strictly isolated to generation store.
    generation.startGenerating('letter', 'rec-standalone');
    emitProgress({
      payload: {
        type: 'letter',
        status: 'generating',
        recording_id: 'rec-standalone',
        progress: standaloneStats,
      },
    });
    expect(mockPipelineSetProgressStats).not.toHaveBeenCalled();
    expect(generation.state.progressStatus).toBe('Letter: generating');
    expect(generation.state.progress).toEqual(standaloneStats);

    // Concurrent pipeline SOAP event clears/updates pipeline without clobbering standalone generation.
    emitProgress({
      payload: {
        type: 'soap',
        status: 'completed',
        recording_id: 'rec-pipeline',
      },
    });
    expect(mockPipelineSetProgressStats).toHaveBeenCalledWith('rec-pipeline', null);
    expect(generation.state.progress).toEqual(standaloneStats);
    expect(generation.state.progressStatus).toBe('Letter: generating');
  });

  it('scopes .selected-recording-banner strictly to recording-bound tabs', async () => {
    mockGetSettings.mockResolvedValue({
      ...baseConfig,
      tos_accepted_at: '2026-12-13T10:00:00.000Z',
      onboarding_completed: true,
    });
    mockRecordingsState.selectedRecording = {
      id: 'rec-patient-a',
      filename: 'visit.wav',
      created_at: '2026-12-13T10:00:00.000Z',
      patient_name: 'Patient A',
      soap_note: 'SOAP text',
    };

    const { container } = render(App);
    await screen.findByTestId('record-tab');
    await waitFor(() => expect(sidebarControl.setActiveTab).not.toBeNull());

    // Standalone / non-recording-bound tabs must NEVER show the selected-recording banner.
    for (const tab of ['record', 'chat', 'translate', 'letter_writer', 'recordings']) {
      sidebarControl.setActiveTab!(tab);
      await waitFor(() => {
        expect(container.querySelector('.selected-recording-banner')).toBeNull();
      });
    }

    // Recording-bound tabs MUST show the selected-recording banner.
    for (const tab of ['generate', 'transcript', 'soap', 'referral', 'letter', 'peer_discussion']) {
      sidebarControl.setActiveTab!(tab);
      await waitFor(() => {
        const banner = container.querySelector('.selected-recording-banner');
        expect(banner).not.toBeNull();
        expect(banner?.textContent).toContain('Patient A');
      });
    }
  });

  it('Cmd/Ctrl+Shift+R on Peer Discussion opens Peer Discussion instead of falling through to SOAP', async () => {
    mockGetSettings.mockResolvedValue({
      ...baseConfig,
      tos_accepted_at: '2026-12-13T10:00:00.000Z',
      onboarding_completed: true,
    });
    mockRecordingsState.selectedRecording = {
      id: 'rec-pd',
      filename: 'pd.wav',
      created_at: '2026-12-13T10:00:00.000Z',
      patient_name: 'Patient PD',
      soap_note: 'SOAP NOTE CONTENT',
      peer_discussion: 'PEER DISCUSSION CONTENT',
    };

    const openSoapSpy = vi.spyOn(rsvp, 'openSoap');
    const openGenericSpy = vi.spyOn(rsvp, 'openGeneric');

    render(App);
    await screen.findByTestId('record-tab');
    await waitFor(() => expect(sidebarControl.setActiveTab).not.toBeNull());

    sidebarControl.setActiveTab!('peer_discussion');
    await screen.findByTestId('editor-tab');

    await fireEvent.keyDown(window, { metaKey: true, shiftKey: true, key: 'R' });
    expect(openSoapSpy).not.toHaveBeenCalled();
    expect(openGenericSpy).toHaveBeenCalledWith('PEER DISCUSSION CONTENT', 'letter');
    expect(rsvp.state.reader.open).toBe(true);
  });

  it('#87.17: Cmd/Ctrl+Shift+R on an empty peer_discussion/referral/letter tab does NOT fall through to SOAP', async () => {
    mockGetSettings.mockResolvedValue({
      ...baseConfig,
      tos_accepted_at: '2026-12-13T10:00:00.000Z',
      onboarding_completed: true,
    });
    mockRecordingsState.selectedRecording = {
      id: 'rec-empty-doc-tabs',
      filename: 'visit.wav',
      created_at: '2026-12-13T10:00:00.000Z',
      patient_name: 'Patient EmptyTabs',
      soap_note: 'EXISTING SOAP NOTE',
      referral: null,
      letter: null,
      peer_discussion: null,
    };

    const openSoapSpy = vi.spyOn(rsvp, 'openSoap');
    const openGenericSpy = vi.spyOn(rsvp, 'openGeneric');

    render(App);
    await screen.findByTestId('record-tab');
    await waitFor(() => expect(sidebarControl.setActiveTab).not.toBeNull());

    for (const emptyTab of ['peer_discussion', 'referral', 'letter', 'transcript'] as const) {
      sidebarControl.setActiveTab!(emptyTab);
      await screen.findByTestId('editor-tab');

      await fireEvent.keyDown(window, { metaKey: true, shiftKey: true, key: 'R' });
      expect(openSoapSpy).not.toHaveBeenCalled();
      expect(openGenericSpy).not.toHaveBeenCalled();
      expect(rsvp.state.reader.open).toBe(false);
      expect(rsvp.state.picker.open).toBe(false);
    }

    // On a non-editor tab like 'generate', fallback to SOAP still works.
    sidebarControl.setActiveTab!('generate');
    await screen.findByTestId('generate-tab');
    await fireEvent.keyDown(window, { metaKey: true, shiftKey: true, key: 'R' });
    expect(openSoapSpy).toHaveBeenCalledWith('EXISTING SOAP NOTE');
  });

  it('does not flash Retry editor initialization during async startup, shows it cleanly on init failure, and avoids duplicating EditorTab message', async () => {
    mockGetSettings.mockResolvedValue({
      ...baseConfig,
      tos_accepted_at: '2026-12-13T10:00:00.000Z',
      onboarding_completed: true,
    });
    // Simulate normal async startup: not ready yet, no failure.
    mockEditState.set({ ready: false, failed: false, message: '' });

    render(App);
    await screen.findByTestId('record-tab');
    await waitFor(() => expect(sidebarControl.setActiveTab).not.toBeNull());

    expect(screen.queryByRole('button', { name: /Retry editor initialization/i })).toBeNull();

    // Actual init failure on a non-editor tab -> shows styled alert banner with message + retry button.
    const errMsg = 'Document editing could not be initialized. Your drafts are safe — click Retry to reconnect the editor.';
    mockEditState.set({ ready: false, failed: true, message: errMsg });
    const alertBanner = await screen.findByRole('alert');
    expect(alertBanner.textContent).toContain(errMsg);
    const retryBtn = screen.getByRole('button', { name: /Retry editor initialization/i });
    mockEditStart.mockClear();
    await fireEvent.click(retryBtn);
    expect(mockEditStart).toHaveBeenCalledTimes(1);

    // On an EditorTab (e.g. soap), EditorTab already renders $editParticipant.message,
    // so App.svelte must not duplicate that copy while keeping the Retry action available.
    sidebarControl.setActiveTab!('soap');
    await screen.findByTestId('editor-tab');
    await waitFor(() => {
      const banner = screen.getByRole('alert');
      expect(banner.textContent).not.toContain(errMsg);
      expect(screen.getByRole('button', { name: /Retry editor initialization/i })).toBeTruthy();
    });
  });

  it('does not mount StatusBadge or poll sharing_status from App', async () => {
    mockGetSettings.mockResolvedValue({
      ...baseConfig,
      tos_accepted_at: '2026-12-13T10:00:00.000Z',
      onboarding_completed: true,
    });

    render(App);
    await screen.findByTestId('record-tab');

    expect(screen.queryByTestId('status-badge')).toBeNull();
    expect(mockInvoke.mock.calls.some(([cmd]) => cmd === 'sharing_status')).toBe(false);
  });
});
