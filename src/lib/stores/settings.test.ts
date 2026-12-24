import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import type { AppConfig } from '../types';

// Mock the API layer so we control load/save outcomes without Tauri.
const mockGetSettings = vi.fn();
const mockSaveSettings = vi.fn();
vi.mock('../api/settings', () => ({
  getSettings: (...args: unknown[]) => mockGetSettings(...args),
  saveSettings: (...args: unknown[]) => mockSaveSettings(...args),
}));

// Import AFTER mocks are registered.
const { settings } = await import('./settings.svelte');

/** Saves held by the current test. The store is a singleton, so a test that
 *  ends early must not leave a held save sitting in its queue — every one is
 *  released when the test is torn down, and the queue is left to drain. */
const heldSaves: Array<() => void> = [];
afterEach(async () => {
  heldSaves.splice(0).forEach((release) => release());
  await new Promise<void>((resolve) => setTimeout(resolve, 0));
});

/** Holds the next save until the returned function runs. */
function holdNextSave(): () => void {
  let release!: () => void;
  mockSaveSettings.mockReturnValueOnce(
    new Promise<void>((resolve) => { release = resolve; }),
  );
  heldSaves.push(release);
  return release;
}

/** Fails the next save when the returned function is given the reason. */
function failNextSave(): (reason: Error) => void {
  let fail!: (reason: Error) => void;
  mockSaveSettings.mockReturnValueOnce(
    new Promise<void>((_resolve, reject) => { fail = reject; }),
  );
  heldSaves.push(() => fail(new Error('the test ended before this save failed')));
  return fail;
}

const sampleConfig: AppConfig = {
  ...settings.state, // start from defaults
  ai_provider: 'ollama',
  ollama_host: '192.168.1.100',
  onboarding_completed: true,
};

describe('SettingsStore — subscribe / notify', () => {
  beforeEach(() => {
    mockGetSettings.mockReset();
    mockSaveSettings.mockReset();
    vi.clearAllMocks();
    // Reset singleton flags so each test starts clean.
    settings.loaded = false;
    settings.loadError = false;
  });

  it('defaults theme to dark (matching Rust AppConfig::default)', () => {
    expect(sampleConfig.theme).toBe('dark');
  });

  it('defaults ai_model to empty string and backup_source_qualification to null', () => {
    expect(sampleConfig.ai_model).toBe('');
    expect(sampleConfig.backup_source_qualification).toBeNull();
  });

  it('defaults diarization options to streaming on and LLM refine/role labels off', () => {
    expect(sampleConfig.diarization_streaming).toBe(true);
    expect(sampleConfig.diarization_llm_refine).toBe(false);
    expect(sampleConfig.diarization_role_labels).toBe(false);
  });

  it('discards an older settings load and a load whose owner stopped', async () => {
    let first!: (config: AppConfig) => void;
    let second!: (config: AppConfig) => void;
    mockGetSettings.mockReturnValueOnce(new Promise<AppConfig>((resolve) => { first = resolve; }))
      .mockReturnValueOnce(new Promise<AppConfig>((resolve) => { second = resolve; }));
    const older = settings.load(); const newer = settings.load();
    second({ ...sampleConfig, omlx_port: 8001 }); await newer;
    first({ ...sampleConfig, omlx_port: 8000 }); await older;
    expect(settings.state.omlx_port).toBe(8001);
    mockGetSettings.mockResolvedValue({ ...sampleConfig, omlx_port: 9000 });
    await settings.load(() => false);
    expect(settings.state.omlx_port).toBe(8001);
  });

  it('forwards the confirmed purge count through updateField to persistence', async () => {
    mockGetSettings.mockResolvedValue({ ...sampleConfig, trash_retention_days: 30 });
    await settings.load();
    await settings.updateField('trash_retention_days', 7, 3);
    expect(mockSaveSettings).toHaveBeenLastCalledWith(expect.objectContaining({ trash_retention_days: 7 }), 3);
  });

  it('exposes only the persisted backend trash window, not an unsaved draft', async () => {
    mockGetSettings.mockResolvedValue({ ...sampleConfig, trash_retention_days: 7 });
    await settings.load();
    expect(settings.trashRetentionDays).toBe(7);
    settings.state = { ...settings.state, trash_retention_days: 14 };
    expect(settings.trashRetentionDays).toBe(7);
  });

  it('subscribe emits current value immediately (store contract)', () => {
    const seen: AppConfig[] = [];
    const unsub = settings.subscribe((v) => seen.push(v));
    expect(seen).toHaveLength(1);
    expect(seen[0]).toBe(settings.state);
    unsub();
  });

  it('subscribe is notified after load() replaces state', async () => {
    mockGetSettings.mockResolvedValue(sampleConfig);
    const seen: AppConfig[] = [];
    const unsub = settings.subscribe((v) => seen.push(v));

    await settings.load();

    // At least 2 emissions: initial + post-load.
    expect(seen.length).toBeGreaterThanOrEqual(2);
    expect(seen[seen.length - 1].ollama_host).toBe('192.168.1.100');
    unsub();
  });

  it('unsubscribe stops notifications', async () => {
    mockGetSettings.mockResolvedValue(sampleConfig);
    const seen: AppConfig[] = [];
    const unsub = settings.subscribe((v) => seen.push(v));
    unsub();

    await settings.load();
    // No additional notification after unsubscribe (beyond the initial emit).
    expect(seen).toHaveLength(1);
  });

  it('multiple subscribers each get notified', async () => {
    mockGetSettings.mockResolvedValue(sampleConfig);
    let countA = 0;
    let countB = 0;
    const unsubA = settings.subscribe(() => countA++);
    const unsubB = settings.subscribe(() => countB++);

    await settings.load();

    expect(countA).toBeGreaterThanOrEqual(2);
    expect(countB).toBeGreaterThanOrEqual(2);
    unsubA();
    unsubB();
  });
});

describe('SettingsStore — load error handling', () => {
  beforeEach(() => {
    mockGetSettings.mockReset();
    vi.clearAllMocks();
    settings.loaded = false;
    settings.loadError = false;
  });

  it('sets loadError on failure without throwing', async () => {
    mockGetSettings.mockRejectedValue(new Error('IPC failed'));
    await settings.load();
    expect(settings.loadError).toBe(true);
    expect(settings.loaded).toBe(false);
  });

  it('clears loadError on successful reload', async () => {
    mockGetSettings.mockRejectedValue(new Error('fail'));
    await settings.load();
    expect(settings.loadError).toBe(true);

    mockGetSettings.mockResolvedValue(sampleConfig);
    await settings.load();
    expect(settings.loadError).toBe(false);
    expect(settings.loaded).toBe(true);
  });

  it('post-boot load() failure preserves loaded=true, loadError=false, and existing state/serverState (#2)', async () => {
    const consoleSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    try {
      mockGetSettings.mockResolvedValueOnce(sampleConfig);
      expect(await settings.load()).toBe(true);
      expect(settings.loaded).toBe(true);
      expect(settings.loadError).toBe(false);
      const prevState = settings.state;
      const prevCommitted = settings.committedState;

      mockGetSettings.mockRejectedValueOnce(new Error('transient DB busy'));
      const ok = await settings.load();
      expect(ok).toBe(false);
      expect(settings.loaded).toBe(true);
      expect(settings.loadError).toBe(false);
      expect(settings.state).toBe(prevState);
      expect(settings.committedState).toBe(prevCommitted);
    } finally {
      consoleSpy.mockRestore();
    }
  });
});

describe('SettingsStore — save guard', () => {
  beforeEach(() => {
    mockGetSettings.mockReset();
    mockSaveSettings.mockReset();
    vi.clearAllMocks();
    settings.loaded = false;
    settings.loadError = false;
  });

  it('refuses to save when not loaded', async () => {
    // Ensure not loaded
    settings.loaded = false;
    await settings.save(sampleConfig);
    expect(mockSaveSettings).not.toHaveBeenCalled();
  });
});

describe('SettingsStore — updateField save-queue resurrection', () => {
  beforeEach(() => {
    mockGetSettings.mockReset();
    mockSaveSettings.mockReset();
    vi.clearAllMocks();
    settings.loaded = false;
    settings.loadError = false;
  });

  it('a queued updateField does not resurrect a sibling change whose save failed', async () => {
    // Load a base config from the "server".
    mockGetSettings.mockResolvedValue(sampleConfig);
    await settings.load();

    // First queued save fails; the post-failure reload returns the
    // pristine server config (without the rejected change).
    const saveA = settings.updateField('ollama_host', '10.0.0.9');
    mockSaveSettings.mockRejectedValueOnce(new Error('save a failed'));
    const saveB = settings.updateField('lmstudio_host', '10.0.0.10');

    await expect(saveA).rejects.toThrow('save a failed');
    await saveB;

    expect(mockSaveSettings).toHaveBeenCalledTimes(2);
    // B's payload must be derived from the ROLLED-BACK server state —
    // A's rejected ollama_host must NOT ride along (the old behavior sent
    // B's call-time optimistic snapshot, which contained it).
    const payloadB = mockSaveSettings.mock.calls[1][0] as AppConfig;
    expect(payloadB.ollama_host).toBe(sampleConfig.ollama_host);
    expect(payloadB.lmstudio_host).toBe('10.0.0.10');
  });

  it('a queued save does not resurrect a rolled-back change or clobber a landed updateField', async () => {
    mockGetSettings.mockResolvedValue(sampleConfig);
    await settings.load();

    // saveA intends a whole-config change (two fields) but fails and is
    // rolled back by the reload; updateField lands a different field while
    // a second save sits queued behind it.
    const base = { ...settings.state };
    const saveA = settings.save({ ...base, ollama_host: '10.9.9.9', ai_model: 'x' });
    mockSaveSettings.mockRejectedValueOnce(new Error('save a failed'));
    const fieldB = settings.updateField('temperature', 0.5);
    const saveC = settings.save({ ...settings.state, ai_model: 'y' });

    await expect(saveA).rejects.toThrow('save a failed');
    await fieldB;
    await saveC;

    // C's payload: derived from the drained server state (temperature
    // landed; ollama_host rolled back) plus ONLY C's intended delta
    // (ai_model). The old behavior sent C's call-time snapshot, which
    // contained A's rejected ollama_host and predated B's temperature.
    const payloadC = mockSaveSettings.mock.calls[2][0] as AppConfig;
    expect(payloadC.ollama_host).toBe(sampleConfig.ollama_host);
    expect(payloadC.temperature).toBe(0.5);
    expect(payloadC.ai_model).toBe('y');
  });

  it('successful updateFields chain onto the persisted state', async () => {
    mockGetSettings.mockResolvedValue(sampleConfig);
    await settings.load();
    mockSaveSettings.mockResolvedValue(undefined);

    await settings.updateField('ollama_host', '10.0.0.9');
    await settings.updateField('lmstudio_host', '10.0.0.10');

    expect(mockSaveSettings).toHaveBeenCalledTimes(2);
    const payloadA = mockSaveSettings.mock.calls[0][0] as AppConfig;
    const payloadB = mockSaveSettings.mock.calls[1][0] as AppConfig;
    expect(payloadA.ollama_host).toBe('10.0.0.9');
    // B is A's persisted result + B's delta.
    expect(payloadB.ollama_host).toBe('10.0.0.9');
    expect(payloadB.lmstudio_host).toBe('10.0.0.10');
  });

  it('rolls back settings.state to serverState even when both saveSettings and fallback getSettings fail', async () => {
    mockGetSettings.mockResolvedValueOnce({ ...sampleConfig, trash_retention_days: 30, retention_days: 90 });
    await settings.load();

    // Both saveSettings and the recovery getSettings fail.
    mockSaveSettings.mockRejectedValueOnce(new Error('disk full'));
    mockGetSettings.mockRejectedValueOnce(new Error('db locked'));
    await expect(settings.updateField('trash_retention_days', 7, 2)).rejects.toThrow('disk full');
    expect(settings.state.trash_retention_days).toBe(30);
    expect(settings.trashRetentionDays).toBe(30);

    // Same guarantee for retention_days double failure.
    mockSaveSettings.mockRejectedValueOnce(new Error('disk full'));
    mockGetSettings.mockRejectedValueOnce(new Error('db locked'));
    await expect(settings.updateField('retention_days', 365)).rejects.toThrow('disk full');
    expect(settings.state.retention_days).toBe(90);
    expect(settings.retentionDays).toBe(90);
  });
});

describe('SettingsStore — pendingSaves', () => {
  beforeEach(() => {
    mockGetSettings.mockReset();
    mockSaveSettings.mockReset();
    vi.clearAllMocks();
    settings.loaded = false;
  });

  it('counts a save until it has reached the backend, success or not', async () => {
    mockGetSettings.mockResolvedValueOnce(sampleConfig);
    await settings.load();
    expect(settings.pendingSaves).toBe(0);

    let release!: () => void;
    mockSaveSettings.mockReturnValueOnce(new Promise<void>((resolve) => { release = resolve; }));
    const saving = settings.updateField('stt_remote_host', '192.168.1.42');
    // The state already shows the edit, but nothing is saved yet.
    expect(settings.state.stt_remote_host).toBe('192.168.1.42');
    expect(settings.pendingSaves).toBe(1);

    release();
    await saving;
    expect(settings.pendingSaves).toBe(0);

    mockSaveSettings.mockRejectedValueOnce(new Error('disk full'));
    await expect(settings.updateField('stt_remote_host', 'x')).rejects.toThrow('disk full');
    expect(settings.pendingSaves).toBe(0);
  });
});

describe('SettingsStore — rollback and commit reconciliation', () => {
  beforeEach(() => {
    mockGetSettings.mockReset();
    mockSaveSettings.mockReset();
    vi.clearAllMocks();
    settings.loaded = false;
  });

  it('keeps the edits still queued behind a failed save, and confirms the later success', async () => {
    mockGetSettings.mockResolvedValue(sampleConfig);
    await settings.load();
    let failHost!: (reason: Error) => void;
    mockSaveSettings.mockReturnValueOnce(new Promise<void>((_resolve, reject) => { failHost = reject; }));
    // An older Host save, which will fail…
    const hostSave = settings.updateField('stt_remote_host', 'localhost').catch(() => {});
    await Promise.resolve();
    // …and a newer engine choice queued behind it.
    const engineSave = settings.updateField('stt_remote_engine', 'cohere' as never);

    failHost(new Error('disk full'));
    await hostSave;
    // The rollback restored what is persisted — and kept the newer edit.
    expect(settings.state.stt_remote_host).toBe(sampleConfig.stt_remote_host);
    expect(settings.state.stt_remote_engine).toBe('cohere');

    await engineSave;
    // Public state, what is persisted, and the last committed snapshot agree.
    expect(settings.state.stt_remote_engine).toBe('cohere');
    expect(settings.committedState?.stt_remote_engine).toBe('cohere');
    expect(settings.committedState?.stt_remote_host).toBe(sampleConfig.stt_remote_host);
  });

  it('a successful commit never overwrites a newer action on the same key', async () => {
    mockGetSettings.mockResolvedValue(sampleConfig);
    await settings.load();
    let releaseFirst!: () => void;
    mockSaveSettings.mockReturnValueOnce(new Promise<void>((resolve) => { releaseFirst = resolve; }));
    const toCohere = settings.updateField('stt_remote_engine', 'cohere' as never);
    await Promise.resolve();
    const toWhisper = settings.updateField('stt_remote_engine', 'whisper' as never);

    // The first save lands while the second is still queued.
    releaseFirst();
    await toCohere;
    expect(settings.state.stt_remote_engine, 'the newer action still shows').toBe('whisper');
    expect(settings.committedState?.stt_remote_engine, 'and what is persisted is the first').toBe('cohere');

    await toWhisper;
    expect(settings.committedState?.stt_remote_engine).toBe('whisper');
    expect(settings.state.stt_remote_engine).toBe('whisper');
  });

  it('reports which keys still have a write queued or in flight', async () => {
    mockGetSettings.mockResolvedValue(sampleConfig);
    await settings.load();
    expect(settings.isPending('stt_remote_engine')).toBe(false);

    const release = holdNextSave();
    const saving = settings.updateField('stt_remote_engine', 'cohere' as never);
    await Promise.resolve();
    expect(settings.isPending('stt_remote_engine')).toBe(true);
    expect(settings.isPending('language')).toBe(false);

    release();
    await saving;
    expect(settings.isPending('stt_remote_engine')).toBe(false);
  });

  it('a failed recovery leaves no rejected value on show, and a later sibling success vouches only for what it saved', async () => {
    // The double fault: an older Host save is rejected, AND the reload that
    // should show what is saved fails — while a newer engine write sits
    // queued behind both.
    mockGetSettings.mockResolvedValue(sampleConfig);
    await settings.load();
    const savedHost = sampleConfig.stt_remote_host;

    const failHost = failNextSave();
    const hostSave = settings.updateField('stt_remote_host', 'localhost' as never).catch(() => {});
    await Promise.resolve();
    const commitEngine = holdNextSave();
    const engineSave = settings.updateField('stt_remote_engine', 'cohere' as never);
    mockGetSettings.mockRejectedValueOnce(new Error('reload refused'));
    failHost(new Error('disk full'));
    await hostSave;

    // Nothing confirmed what is saved. The rejected address is not shown as
    // if it were; the last known saved one is, with the newer edit on top,
    // and the uncertainty stays visible while the engine write is in flight.
    expect(settings.state.stt_remote_host).toBe(savedHost);
    expect(settings.state.stt_remote_engine).toBe('cohere');
    expect(settings.committedState?.stt_remote_host).toBe(savedHost);
    expect(settings.saveError).toMatch(/could not reload/i);

    commitEngine();
    await engineSave;

    // The sibling's payload was built from the last known saved config, so
    // its success makes displayed, persisted and saved agree again.
    const payload = mockSaveSettings.mock.calls[1][0] as AppConfig;
    expect(payload).toMatchObject({ stt_remote_host: savedHost, stt_remote_engine: 'cohere' });
    expect(settings.committedState).toMatchObject({ stt_remote_host: savedHost, stt_remote_engine: 'cohere' });
    expect(settings.state).toMatchObject({ stt_remote_host: savedHost, stt_remote_engine: 'cohere' });
    expect(settings.saveError).toBeNull();
  });

  it('the uncertainty of a failed recovery outlives the START of a later write, and ends with its outcome', async () => {
    mockGetSettings.mockResolvedValue(sampleConfig);
    await settings.load();
    const failHost = failNextSave();
    const hostSave = settings.updateField('stt_remote_host', 'localhost' as never).catch(() => {});
    await Promise.resolve();
    const failEngine = failNextSave();
    const engineSave = settings.updateField('stt_remote_engine', 'cohere' as never).catch(() => {});
    mockGetSettings.mockRejectedValueOnce(new Error('reload refused'));
    failHost(new Error('disk full'));
    await hostSave;

    const uncertain = settings.saveError;
    expect(uncertain).toMatch(/could not reload/i);
    // The engine write is in flight; that it has STARTED is not a recovery.
    expect(settings.pendingSaves).toBe(1);
    expect(settings.saveError).toBe(uncertain);

    // It fails too — and this time the reload works: what is saved is known
    // again, and the ordinary rollback report replaces the uncertain one.
    mockGetSettings.mockResolvedValueOnce(sampleConfig);
    failEngine(new Error('disk still full'));
    await engineSave;

    expect(settings.pendingSaves).toBe(0);
    expect(settings.saveError).not.toBe(uncertain);
    expect(settings.saveError).toMatch(/have been reloaded/);
    expect(settings.state.stt_remote_host).toBe(sampleConfig.stt_remote_host);
    expect(settings.state.stt_remote_engine).toBe(sampleConfig.stt_remote_engine);
  });

  it('a successful load ends the uncertainty of a failed recovery', async () => {
    mockGetSettings.mockResolvedValue(sampleConfig);
    await settings.load();
    const failHost = failNextSave();
    const hostSave = settings.updateField('stt_remote_host', 'localhost' as never).catch(() => {});
    await Promise.resolve();
    mockGetSettings.mockRejectedValueOnce(new Error('reload refused'));
    failHost(new Error('disk full'));
    await hostSave;
    expect(settings.saveError).toMatch(/could not reload/i);

    // The persisted values are read again — the uncertainty is over.
    await settings.load();
    expect(settings.saveError).toBeNull();
    expect(settings.state.stt_remote_host).toBe(sampleConfig.stt_remote_host);
  });

  it('a reload that lands while a save is in flight preserves queued edits on state and keeps them after commit (#20)', async () => {
    mockGetSettings.mockResolvedValue(sampleConfig);
    await settings.load();
    const release = holdNextSave();
    const saving = settings.updateField('stt_remote_engine', 'cohere' as never);
    await Promise.resolve();
    // Meanwhile the store is reloaded from the server, which has a fresher
    // omlx_port but has not seen the in-flight stt_remote_engine write yet.
    mockGetSettings.mockResolvedValueOnce({ ...sampleConfig, omlx_port: 8099 });
    await settings.load();
    // Queued optimistic edit stays on show while committedState reflects disk.
    expect(settings.state.stt_remote_engine).toBe('cohere');
    expect(settings.state.omlx_port).toBe(8099);
    expect(settings.committedState?.stt_remote_engine).toBe(sampleConfig.stt_remote_engine);
    expect(settings.committedState?.omlx_port).toBe(8099);

    release();
    await saving;

    // The commit keeps the saved value on show and updates committedState.
    expect(settings.state.stt_remote_engine).toBe('cohere');
    expect(settings.committedState?.stt_remote_engine).toBe('cohere');
  });

  it('invalidates an in-flight load() when committed() lands so stale disk state cannot clobber serverState (#20)', async () => {
    mockGetSettings.mockResolvedValueOnce(sampleConfig);
    await settings.load();

    const releaseSave = holdNextSave();
    const saving = settings.updateField('ollama_host', '10.10.10.10');
    await Promise.resolve();

    // Start a load() while the save is in flight (mirrors endpointHealth's
    // shouldApply: settings.state === previous, which stays true across
    // confirmed() when optimistic state already matches).
    let resolveLoad!: (cfg: AppConfig) => void;
    mockGetSettings.mockReturnValueOnce(new Promise<AppConfig>((resolve) => { resolveLoad = resolve; }));
    const previous = settings.state;
    const staleLoad = settings.load(() => settings.state === previous);

    // Save commits BEFORE staleLoad resolves.
    releaseSave();
    await saving;
    expect(settings.state.ollama_host).toBe('10.10.10.10');
    expect(settings.committedState?.ollama_host).toBe('10.10.10.10');

    // Stale pre-save snapshot resolves now — must be discarded.
    resolveLoad(sampleConfig);
    expect(await staleLoad).toBe(false);
    expect(settings.state.ollama_host).toBe('10.10.10.10');
    expect(settings.committedState?.ollama_host).toBe('10.10.10.10');

    // A subsequent write derives from the committed serverState, not the stale load.
    mockSaveSettings.mockResolvedValueOnce(undefined);
    await settings.updateField('lmstudio_host', '10.10.10.20');
    const payload = mockSaveSettings.mock.calls[1][0] as AppConfig;
    expect(payload.ollama_host).toBe('10.10.10.10');
    expect(payload.lmstudio_host).toBe('10.10.10.20');
  });

  it('invalidates an in-flight load() started before updateField() or save() (#20)', async () => {
    mockGetSettings.mockResolvedValueOnce(sampleConfig);
    await settings.load();

    let resolveLoad!: (cfg: AppConfig) => void;
    mockGetSettings.mockReturnValueOnce(new Promise<AppConfig>((resolve) => { resolveLoad = resolve; }));
    const inflightLoad = settings.load();

    mockSaveSettings.mockResolvedValueOnce(undefined);
    await settings.updateField('theme', 'light');

    resolveLoad({ ...sampleConfig, theme: 'dark' });
    expect(await inflightLoad).toBe(false);
    expect(settings.state.theme).toBe('light');
    expect(settings.committedState?.theme).toBe('light');
  });

  it('applyCommitted() preserves queued optimistic edits on state while updating committedState (#20)', async () => {
    mockGetSettings.mockResolvedValueOnce(sampleConfig);
    await settings.load();

    const release = holdNextSave();
    const saving = settings.updateField('theme', 'light');
    await Promise.resolve();

    settings.applyCommitted({ ...sampleConfig, backup_dest_path: '/Volumes/Backup' });
    expect(settings.committedState?.backup_dest_path).toBe('/Volumes/Backup');
    expect(settings.state.backup_dest_path).toBe('/Volumes/Backup');
    expect(settings.state.theme).toBe('light');

    release();
    await saving;
  });

  it('committedState is the last PERSISTED configuration, never the optimistic edit', async () => {
    mockGetSettings.mockResolvedValue(sampleConfig);
    await settings.load();
    expect(settings.committedState).toEqual(sampleConfig);
    let release!: () => void;
    mockSaveSettings.mockReturnValueOnce(new Promise<void>((resolve) => { release = resolve; }));
    const saving = settings.updateField('stt_mode', 'remote' as never);
    await Promise.resolve();
    // The edit is on show already, but nothing is persisted yet.
    expect(settings.state.stt_mode).toBe('remote');
    expect(settings.committedState?.stt_mode).toBe(sampleConfig.stt_mode);
    release();
    await saving;
    expect(settings.committedState?.stt_mode).toBe('remote');
  });

  it('confirmed() preserves settings.state identity and skips duplicate notify() when optimistic values already match', async () => {
    mockGetSettings.mockResolvedValue(sampleConfig);
    await settings.load();

    const notifications: AppConfig[] = [];
    const unsubscribe = settings.subscribe((cfg) => notifications.push(cfg));
    // subscribe() emits current value immediately.
    expect(notifications).toHaveLength(1);

    let release!: () => void;
    mockSaveSettings.mockReturnValueOnce(new Promise<void>((resolve) => { release = resolve; }));
    const saving = settings.updateField('theme', 'light');
    // Optimistic update triggers exactly 1 notification and creates a new state object.
    expect(notifications).toHaveLength(2);
    const optimisticRef = settings.state;

    release();
    await saving;

    // Commit with identical values must NOT replace settings.state or fire a 2nd notification.
    expect(settings.state).toBe(optimisticRef);
    expect(notifications).toHaveLength(2);
    expect(settings.committedState?.theme).toBe('light');

    // Same for save(): only 1 notification on optimistic write, 0 extra on commit.
    let releaseSave!: () => void;
    mockSaveSettings.mockReturnValueOnce(new Promise<void>((resolve) => { releaseSave = resolve; }));
    const savingAll = settings.save({ ...settings.state, rsvp_wpm: 400 });
    expect(notifications).toHaveLength(3);
    const optimisticSaveRef = settings.state;

    releaseSave();
    await savingAll;
    expect(settings.state).toBe(optimisticSaveRef);
    expect(notifications).toHaveLength(3);
    expect(settings.committedState?.rsvp_wpm).toBe(400);

    unsubscribe();
  });
});
