// @vitest-environment jsdom
import { render, screen, fireEvent, waitFor, cleanup } from '@testing-library/svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import SttRemoteSection from './SttRemoteSection.svelte';
import Audio from './Audio.svelte';
import { settings } from '../../stores/settings.svelte';
import { getApiKey, getSettings, saveSettings, setApiKey, testSttRemoteConnection } from '../../api/settings';
import type { AppConfig } from '../../types';
import { reinitProviders } from '../../api/chat';
import { pairedConnection } from '../../api/sharing';
import { remoteStt } from '../../stores/remoteStt.svelte';

/**
 * Drives SttRemoteSection through the REAL SettingsStore. The store updates
 * its state optimistically, before the queued save reaches the backend, and
 * `get_remote_stt_capabilities` reads the PERSISTED config — so `backend`
 * here answers from what the store has actually saved, the way the backend
 * does, never from the optimistic state.
 */
const PAIRED_BEARER = 'synthetic-pairing-bearer';
const backend = vi.hoisted(() => ({
  committed: null as unknown,
  apiKey: null as string | null,
  pairingBearer: 'synthetic-pairing-bearer' as string | null,
  capabilities: vi.fn<() => Promise<unknown>>(),
}));

vi.mock('../../api/settings', () => ({
  getSettings: vi.fn(async () => backend.committed),
  saveSettings: vi.fn(async (payload: unknown) => {
    backend.committed = payload;
  }),
  getApiKey: vi.fn(async () => backend.apiKey),
  setApiKey: vi.fn(async (_slot: string, key: string) => {
    // Backend key storage preserves empty strings (distinct from absent `null`).
    backend.apiKey = key;
  }),
  testSttRemoteConnection: vi.fn(),
}));
vi.mock('../../api/chat', () => ({ reinitProviders: vi.fn(async () => {}) }));
// The Audio pane's own inputs, for the mode-switch case.
vi.mock('../../api/audio', () => ({
  listAudioDevices: vi.fn(async () => []),
  runMicrophoneProbe: vi.fn(),
}));
vi.mock('../../api/models', () => ({
  listWhisperModels: vi.fn(async () => []),
  listPyannoteModels: vi.fn(async () => []),
  listCohereModels: vi.fn(async () => []),
  downloadModel: vi.fn(),
  deleteModel: vi.fn(),
}));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock('../../stores/toasts.svelte', () => ({ toasts: { error: vi.fn(), success: vi.fn() } }));
vi.mock('../../stores/confirm.svelte', () => ({ confirmDialog: vi.fn(async () => true) }));
vi.mock('../../api/sharing', () => ({
  getRemoteSttCapabilities: backend.capabilities,
  pairedConnection: vi.fn(async () => ({ label: 'Clinic Mac' })),
}));

const PAIRED_HOST = '192.168.4.37';
const PAIRED = {
  uses_paired_server: true,
  legacy_server: false,
  active_engine: 'whisper',
  engines: [
    { id: 'whisper', label: 'Whisper', model: 'large-v3-turbo', available: true, active: true, running: true },
    { id: 'cohere', label: 'Cohere Transcribe 2.0', model: 'cohere-transcribe-2.0', available: true, active: false, running: false },
  ],
};
const MANUAL = { uses_paired_server: false, legacy_server: false, active_engine: '', engines: [] };

/** The backend's ownership rule (`owned_paired_endpoints`), read from what is
 *  PERSISTED: remote mode, the paired address, and a key slot that is either
 *  absent (`null`) or equal to the pairing bearer (a stored empty string does
 *  NOT match a non-empty bearer and is a custom override). */
function isOwnedPaired(): boolean {
  const config = backend.committed as AppConfig;
  const keyOwned = backend.apiKey === null || backend.apiKey === backend.pairingBearer;
  return (
    config.stt_mode === 'remote' &&
    config.stt_remote_host === PAIRED_HOST &&
    keyOwned
  );
}

function discoveryReadsCommittedConfig(pairedDoc: unknown = PAIRED) {
  backend.capabilities.mockImplementation(async () => (isOwnedPaired() ? pairedDoc : MANUAL));
}

/** The persisted configuration the tests start from. */
function pairedConfig(overrides: Partial<AppConfig> = {}): AppConfig {
  return {
    ...settings.state,
    stt_mode: 'remote',
    stt_remote_host: PAIRED_HOST,
    stt_remote_port: 8081,
    stt_remote_engine: null,
    ...overrides,
  };
}

const settle = () => new Promise<void>((resolve) => setTimeout(resolve, 40));

/** Saves held by the current test. The store is a singleton, so a test that
 *  ends early must not leave a held save sitting in its queue — every one is
 *  released when the test is torn down. */
const heldSaves: Array<() => void> = [];

/** Holds the NEXT save the store sends until the returned function is
 *  awaited. Awaiting it first waits for the save to be IN FLIGHT — the store
 *  reaches a queued save a few microtasks after it is asked for. */
function holdNextSave(): () => Promise<void> {
  let commit: (() => void) | undefined;
  let reached!: () => void;
  const inFlight = new Promise<void>((resolve) => { reached = resolve; });
  vi.mocked(saveSettings).mockImplementationOnce(async (payload) => {
    reached();
    await new Promise<void>((resolve) => { commit = resolve; });
    backend.committed = payload;
  });
  // Torn down early: release the save, if it was ever reached.
  heldSaves.push(() => commit?.());
  return async () => {
    await inFlight;
    commit!();
  };
}

/** Fails the NEXT save when the returned function is given the reason. */
function failNextSave() {
  let fail!: (reason: Error) => void;
  vi.mocked(saveSettings).mockImplementationOnce(
    () => new Promise<void>((_resolve, reject) => { fail = reject; }),
  );
  heldSaves.push(() => fail(new Error('the test ended before this save failed')));
  return (reason: Error) => fail(reason);
}

function languageOption(value: string): HTMLOptionElement {
  const select = screen.getByLabelText('Transcription Language') as HTMLSelectElement;
  return [...select.options].find((option) => option.value === value)!;
}

beforeEach(async () => {
  backend.apiKey = null;
  backend.pairingBearer = PAIRED_BEARER;
  backend.committed = pairedConfig();
  vi.mocked(saveSettings).mockReset();
  vi.mocked(saveSettings).mockImplementation(async (payload) => {
    backend.committed = payload;
  });
  vi.mocked(getApiKey).mockReset();
  vi.mocked(getApiKey).mockImplementation(async () => backend.apiKey);
  vi.mocked(setApiKey).mockReset();
  vi.mocked(setApiKey).mockImplementation(async (_slot: string, key: string) => {
    backend.apiKey = key;
  });
  vi.mocked(pairedConnection).mockReset();
  vi.mocked(pairedConnection).mockResolvedValue({ label: 'Clinic Mac' } as Awaited<ReturnType<typeof pairedConnection>>);
  discoveryReadsCommittedConfig();
  await settings.load();
});

afterEach(async () => {
  cleanup();
  heldSaves.splice(0).forEach((release) => release());
  await settle();
});

describe('SttRemoteSection against the real settings store', () => {
  it('drops the paired chooser once a delayed Host save has committed', async () => {
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');

    // The next save sits in the store's queue until `commitSave` fires.
    let commitSave!: () => void;
    vi.mocked(saveSettings).mockImplementationOnce(async (payload) => {
      await new Promise<void>((resolve) => {
        commitSave = resolve;
      });
      backend.committed = payload;
    });
    const host = screen.getByLabelText('Host') as HTMLInputElement;
    host.value = 'localhost';
    await fireEvent.change(host);
    await waitFor(() => expect(commitSave).toBeTypeOf('function'));
    // While the save is in flight the backend still sees the paired server.
    expect(screen.getByLabelText('Transcription engine')).toBeTruthy();

    commitSave();
    await waitFor(() => expect(screen.queryByLabelText('Transcription engine')).toBeNull());
    expect(screen.getByLabelText('Host').closest('details')).toBeNull();
  });

  it('finds the paired chooser once the Local → Remote switch has saved', async () => {
    backend.committed = {
      ...settings.state,
      stt_mode: 'local',
      stt_remote_host: PAIRED_HOST,
      stt_remote_port: 8081,
      stt_remote_engine: null,
    };
    await settings.load();
    render(Audio);
    await screen.findByLabelText('Remote');

    // The mode save sits in the queue while the section is already mounted.
    let commitSave!: () => void;
    vi.mocked(saveSettings).mockImplementationOnce(async (payload) => {
      await new Promise<void>((resolve) => {
        commitSave = resolve;
      });
      backend.committed = payload;
    });
    await fireEvent.click(screen.getByLabelText('Remote'));
    await waitFor(() => expect(commitSave).toBeTypeOf('function'));
    // In flight, the backend still answers for Local mode: no chooser yet.
    expect(screen.queryByLabelText('Transcription engine')).toBeNull();

    commitSave();
    await screen.findByLabelText('Transcription engine');
  });

  it('finds the paired chooser once the address is edited back to the paired server', async () => {
    backend.committed = {
      ...settings.state,
      stt_mode: 'remote',
      stt_remote_host: 'localhost',
      stt_remote_port: 8081,
      stt_remote_engine: null,
    };
    await settings.load();
    render(SttRemoteSection);
    await screen.findByLabelText('Host');

    let commitSave!: () => void;
    vi.mocked(saveSettings).mockImplementationOnce(async (payload) => {
      await new Promise<void>((resolve) => {
        commitSave = resolve;
      });
      backend.committed = payload;
    });
    const host = screen.getByLabelText('Host') as HTMLInputElement;
    host.value = PAIRED_HOST;
    await fireEvent.change(host);
    await waitFor(() => expect(commitSave).toBeTypeOf('function'));

    commitSave();
    await screen.findByLabelText('Transcription engine');
  });

  it('drops the paired chooser once a custom API key has been saved', async () => {
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');

    const key = screen.getByLabelText('API key (optional)') as HTMLInputElement;
    key.value = 'my-own-key';
    await fireEvent.input(key);
    await fireEvent.click(screen.getByRole('button', { name: 'Save key' }));

    await waitFor(() => expect(backend.apiKey).toBe('my-own-key'));
    // A typed-in key is a custom server: the pairing's chooser must go.
    await waitFor(() => expect(screen.queryByLabelText('Transcription engine')).toBeNull());
    expect(screen.getByLabelText('Host').closest('details')).toBeNull();
  });

  it('keeps the paired chooser when a Host save fails and the store rolls back', async () => {
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');

    vi.mocked(saveSettings).mockRejectedValueOnce(new Error('disk full'));
    // The store reloads the saved values and re-renders them; the component
    // follows the rolled-back address.
    await expect(settings.updateField('stt_remote_host', 'localhost')).rejects.toThrow(
      'disk full',
    );
    expect(settings.state.stt_remote_host).toBe(PAIRED_HOST);
    expect(screen.getByLabelText('Transcription engine')).toBeTruthy();
    await waitFor(() =>
      expect((screen.getByLabelText('Host') as HTMLInputElement).value).toBe(PAIRED_HOST),
    );
    expect(backend.committed).toMatchObject({ stt_remote_host: PAIRED_HOST });
  });
});

describe('SttRemoteSection ownership writers (probe, key save, rollback)', () => {
  /** A document that is out of date by the time it arrives. */
  const STALE_COHERE = {
    ...PAIRED,
    active_engine: 'cohere',
    engines: PAIRED.engines.map((engine) => ({ ...engine, active: engine.id === 'cohere' })),
  };
  beforeEach(async () => {
    backend.apiKey = null;
    backend.committed = pairedConfig();
    vi.mocked(saveSettings).mockReset();
    vi.mocked(saveSettings).mockImplementation(async (payload) => {
      backend.committed = payload;
    });
    discoveryReadsCommittedConfig();
    // A call left over from an earlier case must not vouch for this one.
    vi.mocked(reinitProviders).mockClear();
    remoteStt.effectiveEngine = '';
    await settings.load();
  });
  afterEach(() => {
    cleanup();
    remoteStt.effectiveEngine = '';
  });

  it('an older paired Test Connection cannot resurrect paired ownership over a newer custom Host save', async () => {
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');

    // A slow paired test starts first…
    let finishProbe!: (value: unknown) => void;
    backend.capabilities.mockImplementationOnce(
      () => new Promise((resolve) => { finishProbe = resolve; }),
    );
    await fireEvent.click(screen.getByRole('button', { name: 'Test Connection' }));
    // …then the user moves to a custom server, and the post-save discovery
    // has already answered "manual".
    const host = screen.getByLabelText('Host') as HTMLInputElement;
    host.value = 'localhost';
    await fireEvent.change(host);
    await waitFor(() => expect(screen.queryByLabelText('Transcription engine')).toBeNull());

    // Only now does the older paired test complete.
    finishProbe(PAIRED);
    await settle();

    expect(
      screen.queryByLabelText('Transcription engine'),
      'a stale probe must not put the paired chooser back',
    ).toBeNull();
    expect(remoteStt.effectiveEngine).toBe('');
    expect(screen.queryByText(/Connected/)).toBeNull();
  });

  it('an older Refresh cannot overwrite a newer accepted Test Connection', async () => {
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');

    // A slow Refresh starts first; it will bring back an out-of-date answer…
    let finishRefresh!: (value: unknown) => void;
    backend.capabilities.mockImplementationOnce(
      () => new Promise((resolve) => { finishRefresh = resolve; }),
    );
    await fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));
    // …and a newer test answers at once with the server's current state.
    await fireEvent.click(screen.getByRole('button', { name: 'Test Connection' }));
    expect(await screen.findByText(/Connected \u2014 Whisper, Cohere Transcribe 2\.0 available/)).toBeTruthy();

    finishRefresh(STALE_COHERE);
    await settle();

    const select = screen.getByLabelText('Transcription engine') as HTMLSelectElement;
    expect(
      select.options[0].textContent,
      'the newer accepted answer is the one on screen',
    ).toContain('Whisper');
  });

  it('a saved custom key moves off the paired server even when the provider rebuild fails', async () => {
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');
    const key = screen.getByLabelText('API key (optional)') as HTMLInputElement;
    key.value = 'my-own-key';
    await fireEvent.input(key);
    vi.mocked(reinitProviders).mockRejectedValueOnce(new Error('rebuild refused'));

    await fireEvent.click(screen.getByRole('button', { name: 'Save key' }));

    await waitFor(() => expect(screen.queryByLabelText('Transcription engine')).toBeNull());
    expect(backend.apiKey).toBe('my-own-key');
    expect(remoteStt.effectiveEngine).toBe('');
    // The key IS saved; the rebuild's failure is reported on its own.
    const status = await screen.findByText(/Key saved/);
    expect(status.textContent).toContain('rebuild refused');
  });

  it('an older failed Host save does not strand a newer successful engine save', async () => {
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');

    // An older Host save sits in the queue until it fails…
    let failHostSave!: (reason: Error) => void;
    vi.mocked(saveSettings).mockImplementationOnce(
      () => new Promise<void>((_resolve, reject) => { failHostSave = reject; }),
    );
    const hostSave = settings.updateField('stt_remote_host', 'localhost').catch(() => {});
    await waitFor(() => expect(failHostSave).toBeTypeOf('function'));
    // …while the user, chooser still in front of them, picks Cohere.
    await fireEvent.change(screen.getByLabelText('Transcription engine'), { target: { value: 'cohere' } });
    failHostSave(new Error('disk full'));
    await hostSave;
    await settle();
    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    await settle();

    // Public state, what is persisted, and the language guard's identity.
    expect(settings.state.stt_remote_engine).toBe('cohere');
    expect(settings.committedState?.stt_remote_engine).toBe('cohere');
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect((screen.getByLabelText('Transcription engine') as HTMLSelectElement).value).toBe('cohere');
    // The failed edit itself is gone everywhere.
    expect(settings.committedState?.stt_remote_host).toBe(PAIRED_HOST);
    // The live provider is rebuilt from persisted settings: exactly one
    // rebuild was asked for, after the engine choice was made.
    expect(reinitProviders).toHaveBeenCalledTimes(1);
  });
});

describe('SttRemoteSection connection-status ownership', () => {
  const manualSuccess = 'Connected \u2014 1 model';
  /** The status span carries a ✓ in front of the message. */
  const MANUAL_SUCCESS = /Connected \u2014 1 model/;

  beforeEach(async () => {
    vi.mocked(testSttRemoteConnection).mockReset();
    vi.mocked(testSttRemoteConnection).mockResolvedValue(manualSuccess);
    remoteStt.effectiveEngine = '';
  });
  afterEach(() => {
    cleanup();
    remoteStt.effectiveEngine = '';
  });

  it('a failed Refresh retires the Connected result of an older observation', async () => {
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');

    // The paired test succeeds…
    await fireEvent.click(screen.getByRole('button', { name: 'Test Connection' }));
    expect(
      await screen.findByText(/Connected \u2014 Whisper, Cohere Transcribe 2\.0 available/),
    ).toBeTruthy();

    // …then a newer look at the server fails, and the view goes manual.
    backend.capabilities.mockRejectedValueOnce(new Error('office server offline'));
    await fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));
    await screen.findByText(/Could not read the office server's engines/);

    expect(
      screen.queryByText(/Connected \u2014/),
      'a success about an older observation must not sit in the error view',
    ).toBeNull();
  });

  it('an older paired test finishing late cannot erase a newer manual test result', async () => {
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');

    // A slow paired test starts…
    let finishProbe!: (value: unknown) => void;
    backend.capabilities.mockImplementationOnce(
      () => new Promise((resolve) => { finishProbe = resolve; }),
    );
    await fireEvent.click(screen.getByRole('button', { name: 'Test Connection' }));

    // …then the user moves to a custom server, and tests THAT.
    const host = screen.getByLabelText('Host') as HTMLInputElement;
    host.value = 'localhost';
    await fireEvent.change(host);
    await waitFor(() => expect(screen.queryByLabelText('Transcription engine')).toBeNull());
    await fireEvent.click(screen.getByRole('button', { name: 'Test Connection' }));
    expect(await screen.findByText(MANUAL_SUCCESS)).toBeTruthy();

    // Only now does the older paired test finish.
    finishProbe(PAIRED);
    await settle();

    expect(
      screen.getByText(MANUAL_SUCCESS),
      'the newer result belongs to the status; the older test has no claim on it',
    ).toBeTruthy();
  });

  it('an obsolete paired probe settling while a newer paired probe waits cannot erase the newer success', async () => {
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');

    // Paired probe A starts and stays pending.
    let finishProbeA!: (value: unknown) => void;
    backend.capabilities.mockImplementationOnce(
      () => new Promise((resolve) => { finishProbeA = resolve; }),
    );
    await fireEvent.click(screen.getByRole('button', { name: 'Test Connection' }));

    // A newer Refresh succeeds, retiring probe A's status and re-enabling Test Connection.
    backend.capabilities.mockResolvedValueOnce(PAIRED);
    await fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));
    await waitFor(() =>
      expect((screen.getByRole('button', { name: 'Test Connection' }) as HTMLButtonElement).disabled).toBe(false),
    );

    // Paired probe B starts and waits.
    let finishProbeB!: (value: unknown) => void;
    backend.capabilities.mockImplementationOnce(
      () => new Promise((resolve) => { finishProbeB = resolve; }),
    );
    await fireEvent.click(screen.getByRole('button', { name: 'Test Connection' }));
    expect(screen.getByRole('button', { name: 'Testing…' })).toBeTruthy();

    // Probe A settles obsolete while B is still waiting; B must stay Testing.
    finishProbeA(PAIRED);
    await settle();
    expect(screen.getByRole('button', { name: 'Testing…' })).toBeTruthy();

    // Probe B now succeeds; its success must remain visible.
    finishProbeB(PAIRED);
    expect(
      await screen.findByText(/Connected \u2014 Whisper, Cohere Transcribe 2\.0 available/),
    ).toBeTruthy();
    await settle();
    expect(
      screen.getByText(/Connected \u2014 Whisper, Cohere Transcribe 2\.0 available/),
    ).toBeTruthy();
  });

  it('an obsolete paired probe settling while a newer paired probe waits cannot erase the newer error', async () => {
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');

    // Paired probe A starts and stays pending.
    let finishProbeA!: (value: unknown) => void;
    backend.capabilities.mockImplementationOnce(
      () => new Promise((resolve) => { finishProbeA = resolve; }),
    );
    await fireEvent.click(screen.getByRole('button', { name: 'Test Connection' }));

    // A newer Refresh succeeds, retiring probe A's status and re-enabling Test Connection.
    backend.capabilities.mockResolvedValueOnce(PAIRED);
    await fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));
    await waitFor(() =>
      expect((screen.getByRole('button', { name: 'Test Connection' }) as HTMLButtonElement).disabled).toBe(false),
    );

    // Paired probe B starts and waits.
    let failProbeB!: (reason: Error) => void;
    backend.capabilities.mockImplementationOnce(
      () => new Promise((_resolve, reject) => { failProbeB = reject; }),
    );
    await fireEvent.click(screen.getByRole('button', { name: 'Test Connection' }));
    expect(screen.getByRole('button', { name: 'Testing…' })).toBeTruthy();

    // Probe A settles obsolete while B is waiting.
    finishProbeA(PAIRED);
    await settle();
    expect(screen.getByRole('button', { name: 'Testing…' })).toBeTruthy();

    // Probe B fails; its error must remain visible.
    failProbeB(new Error('office server timed out'));
    expect(await screen.findByText(/office server timed out/)).toBeTruthy();
    await settle();
    expect(screen.getByText(/office server timed out/)).toBeTruthy();
  });
});

describe('SttRemoteSection after a recovery that failed', () => {
  beforeEach(() => {
    remoteStt.effectiveEngine = '';
  });
  afterEach(() => {
    cleanup();
    remoteStt.effectiveEngine = '';
  });

  it('a rejected address is not left on show, and a later save does not vouch for it', async () => {
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');

    // The Host save is rejected, and the reload that should show what IS
    // saved fails too…
    const failHostSave = failNextSave();
    vi.mocked(getSettings).mockRejectedValueOnce(new Error('reload refused'));
    const hostSave = settings.updateField('stt_remote_host', 'localhost').catch(() => {});
    await waitFor(() => expect(failHostSave).toBeTypeOf('function'));
    // …while the engine write queued behind both is held for inspection.
    const commitEngine = holdNextSave();
    await fireEvent.change(screen.getByLabelText('Transcription engine'), { target: { value: 'cohere' } });
    failHostSave(new Error('disk full'));
    await hostSave;
    await settle();

    // The rejected address is gone from everywhere the user can see; the
    // last known saved one is on show, the newer engine edit is still
    // pending on top of it, and the uncertainty is said out loud.
    expect(settings.state.stt_remote_host).toBe(PAIRED_HOST);
    expect((screen.getByLabelText('Host') as HTMLInputElement).value).toBe(PAIRED_HOST);
    expect(settings.committedState?.stt_remote_host).toBe(PAIRED_HOST);
    expect(settings.state.stt_remote_engine).toBe('cohere');
    expect(settings.saveError).toMatch(/could not reload/i);

    await commitEngine();
    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    await settle();

    // The engine write saved the LAST KNOWN address with it, so shown,
    // persisted and saved agree once more.
    expect(backend.committed).toMatchObject({ stt_remote_host: PAIRED_HOST, stt_remote_engine: 'cohere' });
    expect(settings.committedState).toMatchObject({ stt_remote_host: PAIRED_HOST, stt_remote_engine: 'cohere' });
    expect(settings.state.stt_remote_host).toBe(PAIRED_HOST);
    expect((screen.getByLabelText('Host') as HTMLInputElement).value).toBe(PAIRED_HOST);
    expect(settings.saveError).toBeNull();
  });
});

describe('engine choice while its save is pending', () => {
  beforeEach(() => {
    remoteStt.effectiveEngine = '';
  });
  afterEach(() => {
    cleanup();
    remoteStt.effectiveEngine = '';
  });

  it('a Cohere selection constrains the language from the moment it is MADE', async () => {
    render(Audio);
    await screen.findByLabelText('Transcription engine');

    const commitEngine = holdNextSave();
    await fireEvent.change(screen.getByLabelText('Transcription engine'), { target: { value: 'cohere' } });
    await waitFor(() => expect(settings.pendingSaves).toBe(1));
    expect(settings.committedState?.stt_remote_engine).toBeNull();

    // Still being saved: the choice is on show, and already in force for
    // the language — a language Cohere refuses cannot be picked meanwhile.
    expect((screen.getByLabelText('Transcription engine') as HTMLSelectElement).value).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    expect(languageOption('').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');
    expect(screen.getByText(/before selecting Cohere/)).toBeTruthy();

    await commitEngine();
    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    await settle();

    // The configuration that committed is one Cohere can transcribe with.
    expect(backend.committed).toMatchObject({ stt_remote_engine: 'cohere', language: 'en-US' });
    expect(settings.committedState).toMatchObject({ stt_remote_engine: 'cohere', language: 'en-US' });
  });

  it('a choice made somewhere else is on show while it is still being saved', async () => {
    render(Audio);
    const select = (await screen.findByLabelText('Transcription engine')) as HTMLSelectElement;
    expect(select.value).toBe('');

    // Not through this picker: another surface saves an engine choice.
    const commitEngine = holdNextSave();
    void settings.updateField('stt_remote_engine', 'cohere').catch(() => {});
    await waitFor(() => expect(settings.pendingSaves).toBe(1));

    // The picker shows the user's latest action, not the value it last
    // managed to save.
    await waitFor(() => expect(select.value).toBe('cohere'));

    await commitEngine();
    await waitFor(() => expect(settings.pendingSaves).toBe(0));
  });

  it('a Whisper selection frees the language only once it has SAVED', async () => {
    backend.committed = pairedConfig({ stt_remote_engine: 'cohere' });
    await settings.load();
    render(Audio);
    await screen.findByLabelText('Transcription engine');

    const commitEngine = holdNextSave();
    await fireEvent.change(screen.getByLabelText('Transcription engine'), { target: { value: 'whisper' } });
    await waitFor(() => expect(settings.pendingSaves).toBe(1));

    // Cohere is still what is saved — and still what would transcribe if
    // this save failed — so Hindi stays refused while it is in flight.
    expect(languageOption('hi-IN').disabled).toBe(true);

    await commitEngine();
    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    await settle();

    expect(languageOption('hi-IN').disabled).toBe(false);
    expect(backend.committed).toMatchObject({ stt_remote_engine: 'whisper' });
  });

  it('a pending Server default selection constrains the language when the paired server runs Cohere', async () => {
    const PAIRED_COHERE = {
      ...PAIRED,
      active_engine: 'cohere',
      engines: PAIRED.engines.map((engine) => ({ ...engine, active: engine.id === 'cohere' })),
    };
    backend.capabilities.mockImplementation(async () => {
      const config = backend.committed as AppConfig;
      const owned =
        config.stt_mode === 'remote' &&
        config.stt_remote_host === PAIRED_HOST &&
        backend.apiKey === null;
      return owned ? PAIRED_COHERE : MANUAL;
    });
    backend.committed = pairedConfig({ stt_remote_engine: 'whisper', language: 'en-US' });
    await settings.load();
    render(Audio);
    await screen.findByLabelText('Transcription engine');
    expect(languageOption('hi-IN').disabled).toBe(false);

    // Selecting Server default (`null`) on a Cohere-active paired server must
    // activate the Cohere language guard immediately while the save is held.
    const commitDefault = holdNextSave();
    await fireEvent.change(screen.getByLabelText('Transcription engine'), { target: { value: '' } });
    await waitFor(() => expect(settings.pendingSaves).toBe(1));
    expect(settings.state.stt_remote_engine).toBeNull();
    expect(settings.committedState?.stt_remote_engine).toBe('whisper');

    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    expect(languageOption('').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: '' } });
    expect(settings.state.language).toBe('en-US');
    expect(screen.getByText(/before selecting Cohere/)).toBeTruthy();

    await commitDefault();
    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    await settle();

    expect(backend.committed).toMatchObject({ stt_remote_engine: null, language: 'en-US' });
    expect(settings.committedState).toMatchObject({ stt_remote_engine: null, language: 'en-US' });
    expect(languageOption('hi-IN').disabled).toBe(true);
  });

  it('a failed pending Server default selection releases the Cohere language restriction', async () => {
    const PAIRED_COHERE = {
      ...PAIRED,
      active_engine: 'cohere',
      engines: PAIRED.engines.map((engine) => ({ ...engine, active: engine.id === 'cohere' })),
    };
    backend.capabilities.mockImplementation(async () => {
      const config = backend.committed as AppConfig;
      const owned =
        config.stt_mode === 'remote' &&
        config.stt_remote_host === PAIRED_HOST &&
        backend.apiKey === null;
      return owned ? PAIRED_COHERE : MANUAL;
    });
    backend.committed = pairedConfig({ stt_remote_engine: 'whisper', language: 'en-US' });
    await settings.load();
    render(Audio);
    await screen.findByLabelText('Transcription engine');

    const failDefault = failNextSave();
    await fireEvent.change(screen.getByLabelText('Transcription engine'), { target: { value: '' } });
    await waitFor(() => expect(settings.pendingSaves).toBe(1));
    expect(languageOption('hi-IN').disabled).toBe(true);

    failDefault(new Error('disk full'));
    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    await settle();

    expect(settings.state.stt_remote_engine).toBe('whisper');
    expect(remoteStt.effectiveEngine).toBe('whisper');
    expect(languageOption('hi-IN').disabled).toBe(false);
    expect(languageOption('').disabled).toBe(false);
  });

  it('a pending paired Cohere save does not restrict a newly custom endpoint once a custom key is saved', async () => {
    backend.committed = pairedConfig({ stt_remote_engine: null, language: 'en-US' });
    await settings.load();
    render(Audio);
    await screen.findByLabelText('Transcription engine');

    // Hold a paired Cohere selection in flight.
    const commitEngine = holdNextSave();
    await fireEvent.change(screen.getByLabelText('Transcription engine'), { target: { value: 'cohere' } });
    await waitFor(() => expect(settings.pendingSaves).toBe(1));
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);

    // Mid-flight, the user saves a custom API key; key persistence, reinit,
    // and ownership discovery complete while the engine save is still held.
    const key = screen.getByLabelText('API key (optional)') as HTMLInputElement;
    key.value = 'my-own-key';
    await fireEvent.input(key);
    await fireEvent.click(screen.getByRole('button', { name: 'Save key' }));

    await waitFor(() => expect(backend.apiKey).toBe('my-own-key'));
    await waitFor(() => expect(screen.queryByLabelText('Transcription engine')).toBeNull());
    expect(screen.getByLabelText('Host').closest('details')).toBeNull();

    // Still pending the older paired engine save, yet ownership is now custom:
    // the language guard must NOT restrict the custom server.
    expect(settings.pendingSaves).toBe(1);
    expect(remoteStt.effectiveEngine).toBe('');
    expect(languageOption('hi-IN').disabled).toBe(false);
    expect(languageOption('').disabled).toBe(false);

    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('hi-IN');

    // Release the held engine save; queued language save commits behind it,
    // and the custom server stays unrestricted.
    await commitEngine();
    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    await settle();

    expect(screen.queryByLabelText('Transcription engine')).toBeNull();
    expect(remoteStt.effectiveEngine).toBe('');
    expect(languageOption('hi-IN').disabled).toBe(false);
    expect(backend.committed).toMatchObject({ language: 'hi-IN' });
  });

  it('keeps the language guard active when Refresh fails during a pending Server default Cohere save', async () => {
    const PAIRED_COHERE = {
      ...PAIRED,
      active_engine: 'cohere',
      engines: PAIRED.engines.map((engine) => ({ ...engine, active: engine.id === 'cohere' })),
    };
    backend.capabilities.mockImplementation(async () => {
      const config = backend.committed as AppConfig;
      const owned =
        config.stt_mode === 'remote' &&
        config.stt_remote_host === PAIRED_HOST &&
        backend.apiKey === null;
      return owned ? PAIRED_COHERE : MANUAL;
    });
    backend.committed = pairedConfig({ stt_remote_engine: 'whisper', language: 'en-US' });
    await settings.load();
    render(Audio);
    await screen.findByLabelText('Transcription engine');
    expect(languageOption('hi-IN').disabled).toBe(false);

    // 1. Select Server default (resolves to Cohere) and hold the save in flight.
    const commitDefault = holdNextSave();
    await fireEvent.change(screen.getByLabelText('Transcription engine'), { target: { value: '' } });
    await waitFor(() => expect(settings.pendingSaves).toBe(1));
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    expect(languageOption('').disabled).toBe(true);

    // 2. Fail Refresh without changing host, port, pairing, or API key.
    backend.capabilities.mockRejectedValueOnce(new Error('office server unreachable'));
    await fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));
    await screen.findByText(/Could not read the office server's engines/);
    // Chooser and Connected status must NOT be faked back into place.
    expect(screen.queryByLabelText('Transcription engine')).toBeNull();
    expect(screen.queryByText(/Connected/)).toBeNull();

    // Endpoint/key unchanged and engine save still pending: unknown discovery
    // must NOT be treated as confirmed custom ownership.
    expect(settings.committedState?.stt_remote_host).toBe(PAIRED_HOST);
    expect(backend.apiKey).toBeNull();
    expect(settings.pendingSaves).toBe(1);
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    expect(languageOption('').disabled).toBe(true);

    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: '' } });
    expect(settings.state.language).toBe('en-US');
    expect(screen.getByText(/before selecting Cohere/)).toBeTruthy();

    // 3. Drain the held engine save (even if post-save discovery still fails).
    backend.capabilities.mockRejectedValueOnce(new Error('office server still unreachable'));
    await commitDefault();
    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    await settle();

    expect(backend.committed).toMatchObject({ stt_remote_engine: null, language: 'en-US' });
    expect(settings.committedState).toMatchObject({ stt_remote_engine: null, language: 'en-US' });
    expect(settings.state).toMatchObject({ stt_remote_engine: null, language: 'en-US' });
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    expect(languageOption('').disabled).toBe(true);
  });

  it('keeps the language guard active when Refresh fails during an explicit pending Cohere save', async () => {
    backend.committed = pairedConfig({ stt_remote_engine: null, language: 'en-US' });
    await settings.load();
    render(Audio);
    await screen.findByLabelText('Transcription engine');
    expect(languageOption('hi-IN').disabled).toBe(false);

    // 1. Select explicit Cohere and hold the save in flight.
    const commitCohere = holdNextSave();
    await fireEvent.change(screen.getByLabelText('Transcription engine'), { target: { value: 'cohere' } });
    await waitFor(() => expect(settings.pendingSaves).toBe(1));
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    expect(languageOption('').disabled).toBe(true);

    // 2. Fail Refresh without changing host, port, pairing, or API key.
    backend.capabilities.mockRejectedValueOnce(new Error('office server unreachable'));
    await fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));
    await screen.findByText(/Could not read the office server's engines/);
    expect(screen.queryByLabelText('Transcription engine')).toBeNull();
    expect(screen.queryByText(/Connected/)).toBeNull();

    expect(settings.committedState?.stt_remote_host).toBe(PAIRED_HOST);
    expect(backend.apiKey).toBeNull();
    expect(settings.pendingSaves).toBe(1);
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    expect(languageOption('').disabled).toBe(true);

    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');

    // 3. Drain the held save and assert final persisted engine/language agree.
    backend.capabilities.mockRejectedValueOnce(new Error('office server still unreachable'));
    await commitCohere();
    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    await settle();

    expect(backend.committed).toMatchObject({ stt_remote_engine: 'cohere', language: 'en-US' });
    expect(settings.committedState).toMatchObject({ stt_remote_engine: 'cohere', language: 'en-US' });
    expect(settings.state).toMatchObject({ stt_remote_engine: 'cohere', language: 'en-US' });
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
  });

  it('releases the language guard after a real Host change even if post-change discovery fails', async () => {
    backend.committed = pairedConfig({ stt_remote_engine: 'cohere', language: 'en-US' });
    await settings.load();
    render(Audio);
    await screen.findByLabelText('Transcription engine');
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);

    // Edit Host to a different server, and fail the subsequent capability fetch.
    backend.capabilities.mockRejectedValue(new Error('custom server unreachable'));
    const host = screen.getByLabelText('Host') as HTMLInputElement;
    host.value = 'localhost';
    await fireEvent.change(host);
    await waitFor(() => expect(settings.committedState?.stt_remote_host).toBe('localhost'));
    await settle();

    // Real endpoint identity changed: the old paired Cohere guard must release.
    expect(remoteStt.effectiveEngine).toBe('');
    expect(languageOption('hi-IN').disabled).toBe(false);
    expect(languageOption('').disabled).toBe(false);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    expect(backend.committed).toMatchObject({ stt_remote_host: 'localhost', language: 'hi-IN' });
  });

  it('releases the language guard when a pending Server default save fails after a failed Refresh', async () => {
    const PAIRED_COHERE = {
      ...PAIRED,
      active_engine: 'cohere',
      engines: PAIRED.engines.map((engine) => ({ ...engine, active: engine.id === 'cohere' })),
    };
    backend.capabilities.mockImplementation(async () => {
      const config = backend.committed as AppConfig;
      const owned =
        config.stt_mode === 'remote' &&
        config.stt_remote_host === PAIRED_HOST &&
        backend.apiKey === null;
      return owned ? PAIRED_COHERE : MANUAL;
    });
    backend.committed = pairedConfig({ stt_remote_engine: 'whisper', language: 'en-US' });
    await settings.load();
    render(Audio);
    await screen.findByLabelText('Transcription engine');

    const failDefault = failNextSave();
    await fireEvent.change(screen.getByLabelText('Transcription engine'), { target: { value: '' } });
    await waitFor(() => expect(settings.pendingSaves).toBe(1));

    // Refresh fails while the save is held: guard stays conservative.
    backend.capabilities.mockRejectedValueOnce(new Error('office server unreachable'));
    await fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));
    await screen.findByText(/Could not read the office server's engines/);
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);

    // Now the pending Server default save fails and rolls back to explicit Whisper.
    backend.capabilities.mockRejectedValueOnce(new Error('office server still unreachable'));
    failDefault(new Error('disk full'));
    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    await settle();

    expect(backend.committed).toMatchObject({ stt_remote_engine: 'whisper' });
    expect(settings.committedState).toMatchObject({ stt_remote_engine: 'whisper' });
    expect(settings.state.stt_remote_engine).toBe('whisper');
    expect(remoteStt.effectiveEngine).toBe('whisper');
    expect(languageOption('hi-IN').disabled).toBe(false);
    expect(languageOption('').disabled).toBe(false);
  });

  it('stays conservative when Server default is pending against a paired server with no known active engine', async () => {
    const PAIRED_UNKNOWN_ACTIVE = {
      ...PAIRED,
      active_engine: '',
      engines: PAIRED.engines.map((engine) => ({ ...engine, active: false })),
    };
    backend.capabilities.mockResolvedValue(PAIRED_UNKNOWN_ACTIVE);
    backend.committed = pairedConfig({ stt_remote_engine: 'whisper', language: 'en-US' });
    await settings.load();
    render(Audio);
    await screen.findByLabelText('Transcription engine');
    expect(languageOption('hi-IN').disabled).toBe(false);

    const commitDefault = holdNextSave();
    await fireEvent.change(screen.getByLabelText('Transcription engine'), { target: { value: '' } });
    await waitFor(() => expect(settings.pendingSaves).toBe(1));

    // No known active engine on the paired server: pending null stays conservative.
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    expect(languageOption('').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');

    await commitDefault();
    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    await settle();
    expect(backend.committed).toMatchObject({ stt_remote_engine: null, language: 'en-US' });
  });
});

describe('credential identity preservation on Save key (backend-faithful bearer)', () => {
  const PAIRED_COHERE = {
    ...PAIRED,
    active_engine: 'cohere',
    engines: PAIRED.engines.map((engine) => ({ ...engine, active: engine.id === 'cohere' })),
  };

  /** Hold the next `getRemoteSttCapabilities` call and return a rejector once
   *  the call is actually in flight. */
  function holdNextCapabilities(): {
    reached: Promise<void>;
    reject: (reason: Error) => void;
    resolve: (value: unknown) => void;
  } {
    let resolveFn!: (value: unknown) => void;
    let rejectFn!: (reason: Error) => void;
    let markReached!: () => void;
    const reached = new Promise<void>((r) => { markReached = r; });
    backend.capabilities.mockImplementationOnce(() => {
      markReached();
      return new Promise((resolve, reject) => {
        resolveFn = resolve;
        rejectFn = reject;
      });
    });
    return {
      reached,
      resolve: (value: unknown) => resolveFn(value),
      reject: (reason: Error) => rejectFn(reason),
    };
  }

  beforeEach(() => {
    remoteStt.effectiveEngine = '';
    backend.pairingBearer = PAIRED_BEARER;
    backend.apiKey = PAIRED_BEARER;
  });

  afterEach(() => {
    cleanup();
    remoteStt.effectiveEngine = '';
  });

  it('committed explicit Cohere + no-op Save key of loaded bearer keeps the guard across pending and failed rediscovery', async () => {
    discoveryReadsCommittedConfig(PAIRED_COHERE);
    backend.committed = pairedConfig({ stt_remote_engine: 'cohere', language: 'en-US' });
    await settings.load();
    render(Audio);
    await screen.findByLabelText('Transcription engine');
    const keyInput = screen.getByLabelText('API key (optional)') as HTMLInputElement;
    await waitFor(() => expect(keyInput.value).toBe(PAIRED_BEARER));

    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    expect(languageOption('').disabled).toBe(true);

    // Click Save key without editing the loaded pairing bearer; hold rediscovery.
    const rediscovery = holdNextCapabilities();
    await fireEvent.click(screen.getByRole('button', { name: 'Save key' }));
    await rediscovery.reached;
    expect(setApiKey).toHaveBeenCalledWith('stt_remote_api_key', PAIRED_BEARER);

    // While rediscovery is pending: credential identity is unchanged, guard holds.
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    expect(languageOption('').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: '' } });
    expect(settings.state.language).toBe('en-US');

    // Now fail rediscovery: chooser clears, but guard still holds.
    rediscovery.reject(new Error('office server unreachable'));
    await screen.findByText(/Could not read the office server's engines/);
    expect(screen.queryByLabelText('Transcription engine')).toBeNull();
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');

    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    await settle();
    expect(backend.apiKey).toBe(PAIRED_BEARER);
    expect(backend.committed).toMatchObject({ stt_remote_engine: 'cohere', language: 'en-US' });
    expect(settings.committedState).toMatchObject({ stt_remote_engine: 'cohere', language: 'en-US' });
    expect(settings.state).toMatchObject({ stt_remote_engine: 'cohere', language: 'en-US' });
  });

  it('committed Server default + no-op Save key of loaded bearer keeps the guard across pending and failed rediscovery', async () => {
    discoveryReadsCommittedConfig(PAIRED_COHERE);
    backend.committed = pairedConfig({ stt_remote_engine: null, language: 'en-US' });
    await settings.load();
    render(Audio);
    await screen.findByLabelText('Transcription engine');
    const keyInput = screen.getByLabelText('API key (optional)') as HTMLInputElement;
    await waitFor(() => expect(keyInput.value).toBe(PAIRED_BEARER));

    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    expect(languageOption('').disabled).toBe(true);

    const rediscovery = holdNextCapabilities();
    await fireEvent.click(screen.getByRole('button', { name: 'Save key' }));
    await rediscovery.reached;
    expect(setApiKey).toHaveBeenCalledWith('stt_remote_api_key', PAIRED_BEARER);

    // While rediscovery is pending: Hindi and Auto-detect stay refused.
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    expect(languageOption('').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');

    // Fail rediscovery: guard remains active and refuses forced Hindi.
    rediscovery.reject(new Error('office server unreachable'));
    await screen.findByText(/Could not read the office server's engines/);
    expect(screen.queryByLabelText('Transcription engine')).toBeNull();
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');

    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    await settle();
    expect(backend.apiKey).toBe(PAIRED_BEARER);
    expect(backend.committed).toMatchObject({ stt_remote_engine: null, language: 'en-US' });
    expect(settings.committedState).toMatchObject({ stt_remote_engine: null, language: 'en-US' });
    expect(settings.state).toMatchObject({ stt_remote_engine: null, language: 'en-US' });
  });

  it('pending explicit Cohere + no-op Save key of loaded bearer keeps the guard across pending and failed rediscovery', async () => {
    discoveryReadsCommittedConfig(PAIRED);
    backend.committed = pairedConfig({ stt_remote_engine: null, language: 'en-US' });
    await settings.load();
    render(Audio);
    await screen.findByLabelText('Transcription engine');
    const keyInput = screen.getByLabelText('API key (optional)') as HTMLInputElement;
    await waitFor(() => expect(keyInput.value).toBe(PAIRED_BEARER));

    const commitCohere = holdNextSave();
    await fireEvent.change(screen.getByLabelText('Transcription engine'), { target: { value: 'cohere' } });
    await waitFor(() => expect(settings.pendingSaves).toBe(1));
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);

    // No-op Save key while Cohere save is still held; hold rediscovery.
    const rediscovery = holdNextCapabilities();
    await fireEvent.click(screen.getByRole('button', { name: 'Save key' }));
    await rediscovery.reached;
    expect(setApiKey).toHaveBeenCalledWith('stt_remote_api_key', PAIRED_BEARER);

    // While rediscovery is held: guard stays active, forced Hindi refused.
    expect(settings.pendingSaves).toBe(1);
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');

    // Fail rediscovery: guard stays active and refuses forced Hindi.
    rediscovery.reject(new Error('office server unreachable'));
    await screen.findByText(/Could not read the office server's engines/);
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');

    // Drain held Cohere save (even if post-save discovery also fails).
    backend.capabilities.mockRejectedValueOnce(new Error('office server still unreachable'));
    await commitCohere();
    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    await settle();

    expect(backend.apiKey).toBe(PAIRED_BEARER);
    expect(backend.committed).toMatchObject({ stt_remote_engine: 'cohere', language: 'en-US' });
    expect(settings.committedState).toMatchObject({ stt_remote_engine: 'cohere', language: 'en-US' });
    expect(settings.state).toMatchObject({ stt_remote_engine: 'cohere', language: 'en-US' });
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
  });

  it('pending Server default + no-op Save key of loaded bearer keeps the guard across pending and failed rediscovery', async () => {
    discoveryReadsCommittedConfig(PAIRED_COHERE);
    backend.committed = pairedConfig({ stt_remote_engine: 'whisper', language: 'en-US' });
    await settings.load();
    render(Audio);
    await screen.findByLabelText('Transcription engine');
    const keyInput = screen.getByLabelText('API key (optional)') as HTMLInputElement;
    await waitFor(() => expect(keyInput.value).toBe(PAIRED_BEARER));

    const commitDefault = holdNextSave();
    await fireEvent.change(screen.getByLabelText('Transcription engine'), { target: { value: '' } });
    await waitFor(() => expect(settings.pendingSaves).toBe(1));
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    expect(languageOption('').disabled).toBe(true);

    const rediscovery = holdNextCapabilities();
    await fireEvent.click(screen.getByRole('button', { name: 'Save key' }));
    await rediscovery.reached;
    expect(setApiKey).toHaveBeenCalledWith('stt_remote_api_key', PAIRED_BEARER);

    // While rediscovery is held: guard stays active, forced Hindi and Auto-detect refused.
    expect(settings.pendingSaves).toBe(1);
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    expect(languageOption('').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: '' } });
    expect(settings.state.language).toBe('en-US');

    // Fail rediscovery: guard stays active.
    rediscovery.reject(new Error('office server unreachable'));
    await screen.findByText(/Could not read the office server's engines/);
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');

    backend.capabilities.mockRejectedValueOnce(new Error('office server still unreachable'));
    await commitDefault();
    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    await settle();

    expect(backend.apiKey).toBe(PAIRED_BEARER);
    expect(backend.committed).toMatchObject({ stt_remote_engine: null, language: 'en-US' });
    expect(settings.committedState).toMatchObject({ stt_remote_engine: null, language: 'en-US' });
    expect(settings.state).toMatchObject({ stt_remote_engine: null, language: 'en-US' });
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
  });

  it('saving a genuinely different key (or clearing to empty string) releases the guard immediately even before rediscovery finishes', async () => {
    discoveryReadsCommittedConfig(PAIRED_COHERE);
    backend.committed = pairedConfig({ stt_remote_engine: 'cohere', language: 'en-US' });
    await settings.load();
    render(Audio);
    await screen.findByLabelText('Transcription engine');
    const keyInput = screen.getByLabelText('API key (optional)') as HTMLInputElement;
    await waitFor(() => expect(keyInput.value).toBe(PAIRED_BEARER));
    expect(remoteStt.effectiveEngine).toBe('cohere');

    // Hold rediscovery so we verify release happens immediately on the real credential change.
    const rediscovery = holdNextCapabilities();
    keyInput.value = 'my-custom-key';
    await fireEvent.input(keyInput);
    await fireEvent.click(screen.getByRole('button', { name: 'Save key' }));
    await rediscovery.reached;

    expect(backend.apiKey).toBe('my-custom-key');
    expect(remoteStt.effectiveEngine).toBe('');
    expect(languageOption('hi-IN').disabled).toBe(false);
    expect(languageOption('').disabled).toBe(false);

    // Forced Hindi is accepted immediately; fail rediscovery and confirm it persists.
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    rediscovery.reject(new Error('custom server unreachable'));
    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    await settle();

    expect(backend.committed).toMatchObject({ language: 'hi-IN' });
    expect(remoteStt.effectiveEngine).toBe('');

    // Empty-string write is preserved as `""` (not coerced to `null`), matching native storage.
    keyInput.value = '';
    await fireEvent.input(keyInput);
    await fireEvent.click(screen.getByRole('button', { name: 'Save key' }));
    await waitFor(() => expect(backend.apiKey).toBe(''));
    expect(isOwnedPaired()).toBe(false);
    expect(remoteStt.effectiveEngine).toBe('');
  });

  it('a failed Save key write does not advance credential identity or release the Cohere guard', async () => {
    discoveryReadsCommittedConfig(PAIRED_COHERE);
    backend.committed = pairedConfig({ stt_remote_engine: 'cohere', language: 'en-US' });
    await settings.load();
    render(Audio);
    await screen.findByLabelText('Transcription engine');
    const keyInput = screen.getByLabelText('API key (optional)') as HTMLInputElement;
    await waitFor(() => expect(keyInput.value).toBe(PAIRED_BEARER));
    expect(remoteStt.effectiveEngine).toBe('cohere');

    const callsBefore = backend.capabilities.mock.calls.length;
    vi.mocked(setApiKey).mockRejectedValueOnce(new Error('keychain locked'));
    keyInput.value = 'unsaved-different-key';
    await fireEvent.input(keyInput);
    await fireEvent.click(screen.getByRole('button', { name: 'Save key' }));

    expect(await screen.findByText(/keychain locked/)).toBeTruthy();
    expect(backend.apiKey).toBe(PAIRED_BEARER);
    expect(backend.capabilities.mock.calls.length).toBe(callsBefore);

    // Guard stays active and refuses forced Hindi.
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    expect(languageOption('').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');

    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    expect(backend.committed).toMatchObject({ stt_remote_engine: 'cohere', language: 'en-US' });
    expect(settings.committedState).toMatchObject({ stt_remote_engine: 'cohere', language: 'en-US' });
  });

  it('delayed initial getApiKey + committed explicit Cohere no-op bearer save keeps the guard through failed rediscovery and late same-bearer resolution', async () => {
    let resolveInitialKey!: (value: string | null) => void;
    vi.mocked(getApiKey).mockImplementationOnce(
      () => new Promise<string | null>((resolve) => { resolveInitialKey = resolve; }),
    );
    discoveryReadsCommittedConfig(PAIRED_COHERE);
    backend.committed = pairedConfig({ stt_remote_engine: 'cohere', language: 'en-US' });
    await settings.load();
    render(Audio);
    await screen.findByLabelText('Transcription engine');
    expect(remoteStt.effectiveEngine).toBe('cohere');

    // Initial getApiKey is still pending (baseline unknown); user enters/autofills the same bearer and clicks Save key.
    const keyInput = screen.getByLabelText('API key (optional)') as HTMLInputElement;
    keyInput.value = PAIRED_BEARER;
    await fireEvent.input(keyInput);

    const rediscovery = holdNextCapabilities();
    await fireEvent.click(screen.getByRole('button', { name: 'Save key' }));
    await rediscovery.reached;
    expect(setApiKey).toHaveBeenCalledWith('stt_remote_api_key', PAIRED_BEARER);

    // While rediscovery is held and initial read is still pending: guard holds.
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    expect(languageOption('').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: '' } });
    expect(settings.state.language).toBe('en-US');

    // Fail rediscovery: guard still holds.
    rediscovery.reject(new Error('office server unreachable'));
    await screen.findByText(/Could not read the office server's engines/);
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');

    // Resolve delayed initial read with the identical bearer after the save: still refused.
    resolveInitialKey(PAIRED_BEARER);
    await settle();
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');

    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    expect(backend.apiKey).toBe(PAIRED_BEARER);
    expect(backend.committed).toMatchObject({ stt_remote_engine: 'cohere', language: 'en-US' });
    expect(settings.committedState).toMatchObject({ stt_remote_engine: 'cohere', language: 'en-US' });
    expect(settings.state).toMatchObject({ stt_remote_engine: 'cohere', language: 'en-US' });
  });

  it('delayed initial getApiKey + committed Server default no-op bearer save keeps the guard through failed rediscovery and late same-bearer resolution', async () => {
    let resolveInitialKey!: (value: string | null) => void;
    vi.mocked(getApiKey).mockImplementationOnce(
      () => new Promise<string | null>((resolve) => { resolveInitialKey = resolve; }),
    );
    discoveryReadsCommittedConfig(PAIRED_COHERE);
    backend.committed = pairedConfig({ stt_remote_engine: null, language: 'en-US' });
    await settings.load();
    render(Audio);
    await screen.findByLabelText('Transcription engine');
    expect(remoteStt.effectiveEngine).toBe('cohere');

    const keyInput = screen.getByLabelText('API key (optional)') as HTMLInputElement;
    keyInput.value = PAIRED_BEARER;
    await fireEvent.input(keyInput);

    const rediscovery = holdNextCapabilities();
    await fireEvent.click(screen.getByRole('button', { name: 'Save key' }));
    await rediscovery.reached;

    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');

    rediscovery.reject(new Error('office server unreachable'));
    await screen.findByText(/Could not read the office server's engines/);
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');

    resolveInitialKey(PAIRED_BEARER);
    await settle();
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');

    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    expect(backend.apiKey).toBe(PAIRED_BEARER);
    expect(backend.committed).toMatchObject({ stt_remote_engine: null, language: 'en-US' });
    expect(settings.committedState).toMatchObject({ stt_remote_engine: null, language: 'en-US' });
    expect(settings.state).toMatchObject({ stt_remote_engine: null, language: 'en-US' });
  });

  it('rejected initial getApiKey + committed explicit Cohere no-op bearer save keeps the guard across pending and failed rediscovery', async () => {
    vi.mocked(getApiKey).mockRejectedValueOnce(new Error('keychain unavailable'));
    discoveryReadsCommittedConfig(PAIRED_COHERE);
    backend.committed = pairedConfig({ stt_remote_engine: 'cohere', language: 'en-US' });
    await settings.load();
    render(Audio);
    await screen.findByLabelText('Transcription engine');
    await settle();
    expect(remoteStt.effectiveEngine).toBe('cohere');

    const keyInput = screen.getByLabelText('API key (optional)') as HTMLInputElement;
    keyInput.value = PAIRED_BEARER;
    await fireEvent.input(keyInput);

    const rediscovery = holdNextCapabilities();
    await fireEvent.click(screen.getByRole('button', { name: 'Save key' }));
    await rediscovery.reached;

    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    expect(languageOption('').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');

    rediscovery.reject(new Error('office server unreachable'));
    await screen.findByText(/Could not read the office server's engines/);
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');

    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    expect(backend.apiKey).toBe(PAIRED_BEARER);
    expect(backend.committed).toMatchObject({ stt_remote_engine: 'cohere', language: 'en-US' });
    expect(settings.committedState).toMatchObject({ stt_remote_engine: 'cohere', language: 'en-US' });
    expect(settings.state).toMatchObject({ stt_remote_engine: 'cohere', language: 'en-US' });
  });

  it('rejected initial getApiKey + committed Server default no-op bearer save keeps the guard across pending and failed rediscovery', async () => {
    vi.mocked(getApiKey).mockRejectedValueOnce(new Error('keychain unavailable'));
    discoveryReadsCommittedConfig(PAIRED_COHERE);
    backend.committed = pairedConfig({ stt_remote_engine: null, language: 'en-US' });
    await settings.load();
    render(Audio);
    await screen.findByLabelText('Transcription engine');
    await settle();
    expect(remoteStt.effectiveEngine).toBe('cohere');

    const keyInput = screen.getByLabelText('API key (optional)') as HTMLInputElement;
    keyInput.value = PAIRED_BEARER;
    await fireEvent.input(keyInput);

    const rediscovery = holdNextCapabilities();
    await fireEvent.click(screen.getByRole('button', { name: 'Save key' }));
    await rediscovery.reached;

    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');

    rediscovery.reject(new Error('office server unreachable'));
    await screen.findByText(/Could not read the office server's engines/);
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');

    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    expect(backend.apiKey).toBe(PAIRED_BEARER);
    expect(backend.committed).toMatchObject({ stt_remote_engine: null, language: 'en-US' });
    expect(settings.committedState).toMatchObject({ stt_remote_engine: null, language: 'en-US' });
    expect(settings.state).toMatchObject({ stt_remote_engine: null, language: 'en-US' });
  });

  it('a different key saved while baseline is unknown invalidates via custom discovery and reconciles without sticking when the delayed baseline resolves', async () => {
    // Part A: authoritative custom discovery releases immediately while initial getApiKey is still pending.
    vi.mocked(getApiKey).mockImplementationOnce(() => new Promise<string | null>(() => {}));
    discoveryReadsCommittedConfig(PAIRED_COHERE);
    backend.committed = pairedConfig({ stt_remote_engine: 'cohere', language: 'en-US' });
    await settings.load();
    render(Audio);
    await screen.findByLabelText('Transcription engine');
    expect(remoteStt.effectiveEngine).toBe('cohere');

    const keyInputA = screen.getByLabelText('API key (optional)') as HTMLInputElement;
    keyInputA.value = 'my-custom-key';
    await fireEvent.input(keyInputA);
    await fireEvent.click(screen.getByRole('button', { name: 'Save key' }));

    await waitFor(() => expect(screen.queryByLabelText('Transcription engine')).toBeNull());
    expect(backend.apiKey).toBe('my-custom-key');
    expect(remoteStt.effectiveEngine).toBe('');
    expect(languageOption('hi-IN').disabled).toBe(false);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    expect(backend.committed).toMatchObject({ language: 'hi-IN' });

    // Part B: even if rediscovery fails while initial getApiKey is pending, resolving the
    // delayed baseline with the original bearer proves the text differed and releases the guard.
    cleanup();
    remoteStt.effectiveEngine = '';
    backend.apiKey = PAIRED_BEARER;
    backend.committed = pairedConfig({ stt_remote_engine: 'cohere', language: 'en-US' });
    await settings.load();
    let resolveInitialKey!: (value: string | null) => void;
    vi.mocked(getApiKey).mockImplementationOnce(
      () => new Promise<string | null>((resolve) => { resolveInitialKey = resolve; }),
    );
    discoveryReadsCommittedConfig(PAIRED_COHERE);
    render(Audio);
    await screen.findByLabelText('Transcription engine');

    const keyInputB = screen.getByLabelText('API key (optional)') as HTMLInputElement;
    keyInputB.value = 'different-custom-key';
    await fireEvent.input(keyInputB);

    const rediscovery = holdNextCapabilities();
    await fireEvent.click(screen.getByRole('button', { name: 'Save key' }));
    await rediscovery.reached;
    rediscovery.reject(new Error('custom server unreachable'));
    await screen.findByText(/Could not read the office server's engines/);

    // Before the delayed baseline resolves, ownership is still unknown (conservative).
    expect(remoteStt.effectiveEngine).toBe('cohere');

    // Resolving the delayed baseline with the original bearer proves the saved key differed:
    // guard releases immediately without clobbering the saved editor value.
    resolveInitialKey(PAIRED_BEARER);
    await waitFor(() => expect(remoteStt.effectiveEngine).toBe(''));
    expect(keyInputB.value).toBe('different-custom-key');
    expect(languageOption('hi-IN').disabled).toBe(false);
    expect(languageOption('').disabled).toBe(false);

    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    expect(backend.apiKey).toBe('different-custom-key');
    expect(backend.committed).toMatchObject({ language: 'hi-IN' });
  });
});

describe('custom-to-paired late baseline reconciliation coherence (R8-W1)', () => {
  const CUSTOM_KEY_A = 'custom-key-A';
  const PAIRED_COHERE = {
    ...PAIRED,
    active_engine: 'cohere',
    engines: PAIRED.engines.map((engine) => ({ ...engine, active: engine.id === 'cohere' })),
  };

  function holdNextCapabilities(): {
    reached: Promise<void>;
    resolve: (value: unknown) => void;
    reject: (reason: Error) => void;
  } {
    let resolveFn!: (value: unknown) => void;
    let rejectFn!: (reason: Error) => void;
    let markReached!: () => void;
    const reached = new Promise<void>((r) => { markReached = r; });
    backend.capabilities.mockImplementationOnce(() => {
      markReached();
      return new Promise((resolve, reject) => {
        resolveFn = resolve;
        rejectFn = reject;
      });
    });
    return {
      reached,
      resolve: (value: unknown) => resolveFn(value),
      reject: (reason: Error) => rejectFn(reason),
    };
  }

  function holdNextPairedLabel(): {
    reached: Promise<void>;
    resolve: (label: string) => void;
  } {
    let resolveFn!: (value: Awaited<ReturnType<typeof pairedConnection>>) => void;
    let markReached!: () => void;
    const reached = new Promise<void>((r) => { markReached = r; });
    vi.mocked(pairedConnection).mockImplementationOnce(() => {
      markReached();
      return new Promise((resolve) => { resolveFn = resolve; });
    });
    return {
      reached,
      resolve: (label: string) =>
        resolveFn({ label } as Awaited<ReturnType<typeof pairedConnection>>),
    };
  }

  async function mountCustomWithHeldInitialKey(engine: 'cohere' | null) {
    let resolveInitialKey!: (value: string | null) => void;
    vi.mocked(getApiKey).mockImplementationOnce(
      () => new Promise<string | null>((resolve) => { resolveInitialKey = resolve; }),
    );
    backend.pairingBearer = PAIRED_BEARER;
    backend.apiKey = CUSTOM_KEY_A;
    discoveryReadsCommittedConfig(PAIRED_COHERE);
    backend.committed = pairedConfig({ stt_remote_engine: engine, language: 'en-US' });
    await settings.load();
    render(Audio);
    // Initial discovery sees custom key A -> manual view, unrestricted.
    await screen.findByLabelText('Host');
    await waitFor(() => expect(screen.queryByLabelText('Transcription engine')).toBeNull());
    expect(remoteStt.effectiveEngine).toBe('');
    return { resolveInitialKey };
  }

  beforeEach(() => {
    remoteStt.effectiveEngine = '';
  });

  afterEach(() => {
    cleanup();
    remoteStt.effectiveEngine = '';
  });

  it.each([
    ['explicit Cohere', 'cohere' as const],
    ['Server default', null],
  ])('schedule 1-2 (%s): late reconciliation while post-save discovery is in flight keeps paired guard coherent', async (_label, engine) => {
    const { resolveInitialKey } = await mountCustomWithHeldInitialKey(engine);

    const keyInput = screen.getByLabelText('API key (optional)') as HTMLInputElement;
    keyInput.value = PAIRED_BEARER;
    await fireEvent.input(keyInput);

    // Hold post-save discovery; fail any later refresh to prove coherence does not rely on recovery.
    const rediscovery = holdNextCapabilities();
    await fireEvent.click(screen.getByRole('button', { name: 'Save key' }));
    await rediscovery.reached;
    expect(backend.apiKey).toBe(PAIRED_BEARER);

    // Resolve initial getApiKey with custom key A while post-save discovery is still in flight.
    resolveInitialKey(CUSTOM_KEY_A);
    await settle();

    // Complete post-save discovery with positively paired Cohere.
    rediscovery.resolve(PAIRED_COHERE);
    await screen.findByLabelText('Transcription engine');
    expect(screen.getByText(/Connected/)).toBeTruthy();

    // Chooser and Connected are paired -> language guard MUST be active immediately.
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    expect(languageOption('').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: '' } });
    expect(settings.state.language).toBe('en-US');

    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    await settle();
    expect(backend.committed).toMatchObject({ stt_remote_engine: engine, language: 'en-US' });
    expect(settings.committedState).toMatchObject({ stt_remote_engine: engine, language: 'en-US' });
    expect(settings.state).toMatchObject({ stt_remote_engine: engine, language: 'en-US' });
  });

  it.each([
    ['explicit Cohere', 'cohere' as const],
    ['Server default', null],
  ])('schedule 1-2 no-outage (%s): guard is active immediately and remains coherent across succeeding refreshes', async (_label, engine) => {
    const { resolveInitialKey } = await mountCustomWithHeldInitialKey(engine);

    const keyInput = screen.getByLabelText('API key (optional)') as HTMLInputElement;
    keyInput.value = PAIRED_BEARER;
    await fireEvent.input(keyInput);

    const rediscovery = holdNextCapabilities();
    await fireEvent.click(screen.getByRole('button', { name: 'Save key' }));
    await rediscovery.reached;

    resolveInitialKey(CUSTOM_KEY_A);
    await settle();

    rediscovery.resolve(PAIRED_COHERE);
    await screen.findByLabelText('Transcription engine');

    // Immediately after publication (before any subsequent refresh): Hindi must be refused.
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');

    // Subsequent Refresh succeeds: guard stays active and persisted language never became hi-IN.
    await fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));
    await settle();
    await waitFor(() => expect(settings.pendingSaves).toBe(0));

    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    expect(backend.committed).toMatchObject({ stt_remote_engine: engine, language: 'en-US' });
    expect(settings.committedState).toMatchObject({ stt_remote_engine: engine, language: 'en-US' });
    expect(settings.state).toMatchObject({ stt_remote_engine: engine, language: 'en-US' });
  });

  it.each([
    ['explicit Cohere', 'cohere' as const],
    ['Server default', null],
  ])('schedule 3-4 (%s): late reconciliation while cosmetic paired label is awaiting keeps paired guard coherent', async (_label, engine) => {
    const { resolveInitialKey } = await mountCustomWithHeldInitialKey(engine);

    const keyInput = screen.getByLabelText('API key (optional)') as HTMLInputElement;
    keyInput.value = PAIRED_BEARER;
    await fireEvent.input(keyInput);

    // Document returns PAIRED_COHERE immediately, but pairedConnection() cosmetic label is held.
    const labelAwait = holdNextPairedLabel();
    await fireEvent.click(screen.getByRole('button', { name: 'Save key' }));
    await labelAwait.reached;

    // Resolve initial getApiKey with custom key A while the cosmetic label lookup is still awaiting.
    resolveInitialKey(CUSTOM_KEY_A);
    await settle();

    // Finish cosmetic label lookup.
    labelAwait.resolve('Clinic Mac');
    await screen.findByLabelText('Transcription engine');
    expect(screen.getByText(/Clinic Mac/)).toBeTruthy();

    // Paired chooser published -> language guard MUST be active immediately.
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    expect(languageOption('').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: '' } });
    expect(settings.state.language).toBe('en-US');

    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    await settle();
    expect(backend.committed).toMatchObject({ stt_remote_engine: engine, language: 'en-US' });
    expect(settings.committedState).toMatchObject({ stt_remote_engine: engine, language: 'en-US' });
    expect(settings.state).toMatchObject({ stt_remote_engine: engine, language: 'en-US' });
  });

  it.each([
    ['explicit Cohere', 'cohere' as const],
    ['Server default', null],
  ])('schedule 5-6 positive control (%s): paired response publishing before old initial read arrives stays guarded', async (_label, engine) => {
    const { resolveInitialKey } = await mountCustomWithHeldInitialKey(engine);

    const keyInput = screen.getByLabelText('API key (optional)') as HTMLInputElement;
    keyInput.value = PAIRED_BEARER;
    await fireEvent.input(keyInput);

    await fireEvent.click(screen.getByRole('button', { name: 'Save key' }));
    await screen.findByLabelText('Transcription engine');
    expect(remoteStt.effectiveEngine).toBe('cohere');

    // Old initial read arrives AFTER the paired response has already published.
    resolveInitialKey(CUSTOM_KEY_A);
    await settle();

    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    expect(languageOption('').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');

    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    expect(backend.committed).toMatchObject({ stt_remote_engine: engine, language: 'en-US' });
    expect(settings.committedState).toMatchObject({ stt_remote_engine: engine, language: 'en-US' });
    expect(settings.state).toMatchObject({ stt_remote_engine: engine, language: 'en-US' });
  });

  /** Flush `hops` microtask turns before invoking `fn`. */
  function afterMicrotasks(hops: number, fn: () => void): void {
    let p = Promise.resolve();
    for (let i = 0; i < hops; i++) {
      p = p.then(() => {});
    }
    void p.then(fn);
  }

  it.each([
    { label: 'explicit Cohere', engine: 'cohere' as const, offset: 1 },
    { label: 'explicit Cohere', engine: 'cohere' as const, offset: 2 },
    { label: 'explicit Cohere', engine: 'cohere' as const, offset: 3 },
    { label: 'Server default', engine: null, offset: 1 },
    { label: 'Server default', engine: null, offset: 2 },
    { label: 'Server default', engine: null, offset: 3 },
  ])('check-to-publication microtask gap ($label, offset $offset): validation and publication execute synchronously with no stale-identity window', async ({ engine, offset }) => {
    const { resolveInitialKey } = await mountCustomWithHeldInitialKey(engine);

    const keyInput = screen.getByLabelText('API key (optional)') as HTMLInputElement;
    keyInput.value = PAIRED_BEARER;
    await fireEvent.input(keyInput);

    // Document returns PAIRED_COHERE; hold the final cosmetic label await so we
    // can schedule late baseline reconciliation at exact microtask offsets after
    // the label resolves (right in the old helper-return-to-caller-publication gap).
    const labelAwait = holdNextPairedLabel();
    await fireEvent.click(screen.getByRole('button', { name: 'Save key' }));
    await labelAwait.reached;

    labelAwait.resolve('Clinic Mac');
    afterMicrotasks(offset, () => resolveInitialKey(CUSTOM_KEY_A));

    await screen.findByLabelText('Transcription engine');
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();

    // Immediately after publication (before any automatic refresh could repair):
    // chooser is paired, so the Cohere language guard MUST already be active.
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    expect(languageOption('').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');

    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    await settle();
    expect(backend.committed).toMatchObject({ stt_remote_engine: engine, language: 'en-US' });
    expect(settings.committedState).toMatchObject({ stt_remote_engine: engine, language: 'en-US' });
    expect(settings.state).toMatchObject({ stt_remote_engine: engine, language: 'en-US' });
  });

  it('S9-1: discarding a stale-epoch fetch schedules a replacement fetch that recovers the paired chooser and settles loading', async () => {
    const { resolveInitialKey } = await mountCustomWithHeldInitialKey('cohere');

    const keyInput = screen.getByLabelText('API key (optional)') as HTMLInputElement;
    keyInput.value = PAIRED_BEARER;
    await fireEvent.input(keyInput);

    // Hold post-save discovery (captured under epoch 0), then hold the replacement
    // fetch so we can verify both discard and replacement recovery explicitly.
    const staleFetch = holdNextCapabilities();
    const replacementFetch = holdNextCapabilities();
    await fireEvent.click(screen.getByRole('button', { name: 'Save key' }));
    await staleFetch.reached;

    // Late initial read proves A !== B and advances keyIdentity to epoch 1 while
    // `staleFetch` is still awaiting under epoch 0.
    resolveInitialKey(CUSTOM_KEY_A);
    await settle();

    // Resolving `staleFetch` must NOT publish under stale epoch 0; instead it must
    // discard the stale result and schedule the replacement fetch under epoch 1.
    staleFetch.resolve(PAIRED_COHERE);
    await replacementFetch.reached;
    expect(screen.queryByLabelText('Transcription engine')).toBeNull();

    // Once the replacement fetch answers under epoch 1, the engine chooser appears,
    // loading settles, and the Cohere language guard is active.
    replacementFetch.resolve(PAIRED_COHERE);
    await screen.findByLabelText('Transcription engine');
    await waitFor(() => expect(screen.queryByText(/checking…/)).toBeNull());
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('hi-IN').disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    expect(settings.state.language).toBe('en-US');

    await waitFor(() => expect(settings.pendingSaves).toBe(0));
    expect(backend.committed).toMatchObject({ stt_remote_engine: 'cohere', language: 'en-US' });
    expect(settings.committedState).toMatchObject({ stt_remote_engine: 'cohere', language: 'en-US' });
  });
});
