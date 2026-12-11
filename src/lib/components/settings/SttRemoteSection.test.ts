// @vitest-environment jsdom
import { render, screen, fireEvent, waitFor, cleanup, within } from '@testing-library/svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import SttRemoteSection from './SttRemoteSection.svelte';
import { remoteStt } from '../../stores/remoteStt.svelte';
import { getApiKey } from '../../api/settings';

const state = vi.hoisted(() => ({
  language: 'en-US',
  stt_mode: 'remote',
  stt_remote_host: '192.168.4.37',
  stt_remote_port: 8081,
  stt_remote_model: 'whisper-1',
  stt_remote_engine: null as 'whisper' | 'cohere' | null,
  allow_public_endpoint: false,
}));
const updateField = vi.hoisted(() => vi.fn<(key: string, value: unknown) => Promise<void>>());
const reinit = vi.hoisted(() => vi.fn(async () => {}));
const capabilities = vi.hoisted(() => vi.fn<() => Promise<unknown>>());
const pairedConnection = vi.hoisted(() => vi.fn<() => Promise<unknown>>());
const testStt = vi.hoisted(() => vi.fn<(...args: unknown[]) => Promise<string>>());
vi.mock('../../stores/settings.svelte', async () => {
  const { writable, fromStore } = await import('svelte/store');
  const source = writable(state);
  const live = fromStore(source);
  updateField.mockImplementation(async (key, value) => {
    Object.assign(state, { [key]: value });
    source.set(state);
  });
  return { settings: { get state() { return live.current; }, isPending: () => false, updateField } };
});
vi.mock('../../api/chat', () => ({ reinitProviders: reinit }));
vi.mock('../../api/settings', () => ({
  getApiKey: vi.fn(async () => null),
  setApiKey: vi.fn(),
  testSttRemoteConnection: testStt,
}));
vi.mock('../../api/sharing', () => ({ getRemoteSttCapabilities: capabilities, pairedConnection }));

function engine(id: 'whisper' | 'cohere', available: boolean, active = false, running = false) {
  const cohere = id === 'cohere';
  return {
    id,
    label: cohere ? 'Cohere Transcribe 2.0' : 'Whisper',
    model: cohere ? 'cohere-transcribe-2.0' : 'large-v3-turbo',
    available,
    active,
    running,
  };
}

/** Both engines installed; Whisper is the office machine's own. */
const DUAL = {
  uses_paired_server: true,
  legacy_server: false,
  active_engine: 'whisper',
  engines: [engine('whisper', true, true, true), engine('cohere', true)],
};
/** A server with only Whisper set up. */
const WHISPER_ONLY = {
  uses_paired_server: true,
  legacy_server: false,
  active_engine: 'whisper',
  engines: [engine('whisper', true, true, true), engine('cohere', false)],
};
/** A v0.88.x server: one engine, read off the model listing. */
const LEGACY = {
  uses_paired_server: true,
  legacy_server: true,
  active_engine: 'cohere',
  engines: [engine('whisper', false), engine('cohere', true, true, true)],
};
/** Both engines installed; the office machine itself runs Cohere. */
const SERVER_DEFAULT_COHERE = {
  uses_paired_server: true,
  legacy_server: false,
  active_engine: 'cohere',
  engines: [engine('whisper', true), engine('cohere', true, true, true)],
};
/** Not paired, or the Host/Port/key were overridden to a custom server. */
const MANUAL = { uses_paired_server: false, legacy_server: false, active_engine: '', engines: [] };
const CLINIC = { lan: '192.168.4.37', tailscale: null, label: 'Clinic Mac', ports: {} };

function engineSelect(): HTMLSelectElement {
  return screen.getByLabelText('Transcription engine') as HTMLSelectElement;
}

function option(value: string): HTMLOptionElement {
  return [...engineSelect().options].find((candidate) => candidate.value === value)!;
}

beforeEach(() => {
  vi.clearAllMocks();
  Object.assign(state, {
    language: 'en-US',
    stt_mode: 'remote',
    stt_remote_host: '192.168.4.37',
    stt_remote_port: 8081,
    stt_remote_engine: null,
  });
  remoteStt.effectiveEngine = '';
  capabilities.mockResolvedValue(DUAL);
  pairedConnection.mockResolvedValue(CLINIC);
  testStt.mockResolvedValue('1 model available');
});

afterEach(() => {
  cleanup();
  remoteStt.effectiveEngine = '';
});

describe('SttRemoteSection on the paired office server', () => {
  it('names the server and offers its engines, with the manual fields tucked away', async () => {
    render(SttRemoteSection);
    const select = (await screen.findByLabelText('Transcription engine')) as HTMLSelectElement;
    expect(screen.getByText(/Clinic Mac/)).toBeTruthy();
    expect([...select.options].map((candidate) => candidate.value)).toEqual(['', 'whisper', 'cohere']);
    // No saved choice: the select follows the server default.
    expect(select.value).toBe('');
    expect(screen.getByText(/Connected/)).toBeTruthy();

    const manual = screen.getByText('Manual server configuration').closest('details') as HTMLDetailsElement;
    expect(manual.open).toBe(false);
    for (const label of ['Host', 'Port', 'Model', 'API key (optional)']) {
      expect(screen.getByLabelText(label).closest('details')).toBe(manual);
    }
    expect(screen.getByRole('button', { name: 'Refresh' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Test Connection' })).toBeTruthy();
    // Refresh re-reads the server's list; it is not a fresh disk inventory.
    expect(screen.getByText(/restart Office Sharing there/)).toBeTruthy();
    expect(capabilities).toHaveBeenCalledTimes(1);
    expect(updateField).not.toHaveBeenCalled();
  });

  it('persists an engine choice and rebuilds the providers', async () => {
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');
    await fireEvent.change(engineSelect(), { target: { value: 'cohere' } });
    await waitFor(() => expect(updateField).toHaveBeenCalledWith('stt_remote_engine', 'cohere'));
    await waitFor(() => expect(reinit).toHaveBeenCalled());
    expect(engineSelect().value).toBe('cohere');

    // Back to the server default.
    await fireEvent.change(engineSelect(), { target: { value: '' } });
    await waitFor(() => expect(updateField).toHaveBeenCalledWith('stt_remote_engine', null));
  });

  it('shows a saved choice that is the server default as selected', async () => {
    state.stt_remote_engine = 'whisper';
    render(SttRemoteSection);
    expect((await screen.findByLabelText('Transcription engine') as HTMLSelectElement).value).toBe('whisper');
  });

  it('disables an engine the server does not have and says why', async () => {
    capabilities.mockResolvedValue(WHISPER_ONLY);
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');
    expect(option('cohere').disabled).toBe(true);
    expect(option('whisper').disabled).toBe(false);
    expect(screen.getByText(/Not set up on the office server/)).toBeTruthy();
  });

  it('explains a legacy single-engine server instead of offering a choice it cannot honour', async () => {
    capabilities.mockResolvedValue(LEGACY);
    render(SttRemoteSection);
    const select = (await screen.findByLabelText('Transcription engine')) as HTMLSelectElement;
    expect(option('whisper').disabled).toBe(true);
    expect(screen.getByText(/older version of FerriScribe/)).toBeTruthy();
    expect(select.value).toBe('');
  });

  it('warns when the saved engine is one the server no longer offers', async () => {
    state.stt_remote_engine = 'cohere';
    capabilities.mockResolvedValue(WHISPER_ONLY);
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');
    expect(screen.getByRole('alert').textContent).toContain('no longer offers Cohere Transcribe 2.0');
  });

  // The backend resolves the pairing's own endpoint and bearer. The manual
  // key is optional and may be absent or still loading — it must not be what
  // the paired test relies on.
  it('tests the connection through the pairing, never with the optional manual key', async () => {
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');
    await fireEvent.click(screen.getByRole('button', { name: 'Test Connection' }));
    await waitFor(() => expect(capabilities).toHaveBeenCalledTimes(2));
    expect(
      await screen.findByText(/Connected \u2014 Whisper, Cohere Transcribe 2\.0 available/),
    ).toBeTruthy();
    expect(testStt).not.toHaveBeenCalled();
  });

  // `getApiKey` resolves asynchronously from the keychain. Until it does, the
  // manual key is unknown — the paired test must not depend on it.
  it('tests the connection while the manual key is still loading', async () => {
    vi.mocked(getApiKey).mockImplementationOnce(() => new Promise(() => {}));
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');
    await fireEvent.click(screen.getByRole('button', { name: 'Test Connection' }));
    expect(
      await screen.findByText(/Connected \u2014 Whisper, Cohere Transcribe 2\.0 available/),
    ).toBeTruthy();
    expect(testStt).not.toHaveBeenCalled();
  });

  it('reports an unreachable office server from the pairing-aware test', async () => {
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');
    capabilities.mockRejectedValueOnce('The office server is offline.');
    await fireEvent.click(screen.getByRole('button', { name: 'Test Connection' }));
    expect((await screen.findByText(/The office server is offline/)).className).toContain('test-error');
    expect(testStt).not.toHaveBeenCalled();
  });

  it('fetches again on Refresh', async () => {
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');
    await fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));
    await waitFor(() => expect(capabilities).toHaveBeenCalledTimes(2));
  });

  it('re-checks ownership when the server address is edited', async () => {
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');
    capabilities.mockResolvedValue(MANUAL);
    const host = screen.getByLabelText('Host') as HTMLInputElement;
    host.value = 'localhost';
    await fireEvent.change(host);
    // Asked again on the optimistic update AND once the save has landed.
    await waitFor(() => expect(capabilities.mock.calls.length).toBeGreaterThanOrEqual(2));
    // The override is the user's own server: the chooser goes away and the
    // manual fields come back out into the open.
    await waitFor(() => expect(screen.queryByLabelText('Transcription engine')).toBeNull());
    expect(screen.getByLabelText('Host').closest('details')).toBeNull();
  });
});

describe('SttRemoteSection language guard', () => {
  it.each(['', 'hi-IN'])('refuses remote Cohere with language %s', async (language) => {
    state.language = language;
    render(SttRemoteSection);
    const select = (await screen.findByLabelText('Transcription engine')) as HTMLSelectElement;
    expect(option('cohere').disabled).toBe(true);
    expect(option('whisper').disabled).toBe(false);
    expect(screen.getByText(/Choose a supported explicit transcription language/)).toBeTruthy();

    // The handler is the guard, not the disabled attribute.
    await fireEvent.change(select, { target: { value: 'cohere' } });
    expect((await screen.findByRole('alert')).textContent).toContain('Choose a supported explicit transcription language');
    expect(updateField).not.toHaveBeenCalledWith('stt_remote_engine', 'cohere');
    expect(select.value).toBe('');
  });

  it('warns that a saved Cohere choice cannot transcribe the current language', async () => {
    state.language = 'hi-IN';
    state.stt_remote_engine = 'cohere';
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');
    expect(screen.getByRole('alert').textContent).toContain(
      'Cohere Transcribe 2.0 cannot transcribe the current language',
    );
  });
});

describe('SttRemoteSection following a server whose own engine is Cohere', () => {
  it('warns that the server default cannot transcribe the current language', async () => {
    state.language = 'hi-IN';
    capabilities.mockResolvedValue(SERVER_DEFAULT_COHERE);
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');
    expect(screen.getByRole('alert').textContent).toContain(
      'default engine (Cohere Transcribe 2.0) cannot transcribe the current language',
    );
    expect(option('whisper').disabled).toBe(false);
  });

  it('refuses switching to a server default that cannot transcribe the current language', async () => {
    state.language = 'hi-IN';
    state.stt_remote_engine = 'whisper';
    capabilities.mockResolvedValue(SERVER_DEFAULT_COHERE);
    render(SttRemoteSection);
    const select = (await screen.findByLabelText('Transcription engine')) as HTMLSelectElement;
    await fireEvent.change(select, { target: { value: '' } });
    expect((await screen.findByRole('alert')).textContent).toContain(
      'Choose a supported explicit transcription language',
    );
    expect(updateField).not.toHaveBeenCalledWith('stt_remote_engine', null);
    expect(select.value).toBe('whisper');
  });

  it('tells the rest of the Audio pane which engine will really transcribe', async () => {
    capabilities.mockResolvedValue(SERVER_DEFAULT_COHERE);
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');
    expect(remoteStt.effectiveEngine).toBe('cohere');
    await fireEvent.change(engineSelect(), { target: { value: 'whisper' } });
    await waitFor(() => expect(remoteStt.effectiveEngine).toBe('whisper'));
  });

  it('publishes nothing once it is gone, and nothing for a custom server', async () => {
    capabilities.mockResolvedValue(MANUAL);
    render(SttRemoteSection);
    await screen.findByLabelText('Host');
    expect(remoteStt.effectiveEngine).toBe('');
    cleanup();
    capabilities.mockResolvedValue(SERVER_DEFAULT_COHERE);
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');
    expect(remoteStt.effectiveEngine).toBe('cohere');
    cleanup();
    expect(remoteStt.effectiveEngine).toBe('');
  });
});

describe('SttRemoteSection off the paired server', () => {
  it('keeps the full manual workflow expanded when the server is a custom one', async () => {
    capabilities.mockResolvedValue(MANUAL);
    render(SttRemoteSection);
    await screen.findByLabelText('Host');
    expect(screen.queryByLabelText('Transcription engine')).toBeNull();
    expect(screen.queryByText(/Clinic Mac/)).toBeNull();
    for (const label of ['Host', 'Port', 'Model', 'API key (optional)']) {
      expect(screen.getByLabelText(label).closest('details')).toBeNull();
    }
    expect(screen.getByRole('button', { name: 'Test Connection' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Refresh' })).toBeNull();
    expect(updateField).not.toHaveBeenCalled();
  });

  it('keeps the manual workflow expanded when the office server cannot be reached, and says so', async () => {
    capabilities.mockRejectedValue('The office server is offline.');
    render(SttRemoteSection);
    expect((await screen.findByRole('alert')).textContent).toContain('The office server is offline');
    expect(screen.getByLabelText('Host').closest('details')).toBeNull();
    expect(screen.getByRole('button', { name: 'Refresh' })).toBeTruthy();
    expect(screen.queryByLabelText('Transcription engine')).toBeNull();
  });

  it('never renders a fetch that a newer one superseded', async () => {
    let resolveStale!: (value: unknown) => void;
    capabilities
      .mockImplementationOnce(() => new Promise((resolve) => { resolveStale = resolve; }))
      .mockResolvedValue(MANUAL);
    render(SttRemoteSection);
    await fireEvent.click(await screen.findByRole('button', { name: 'Refresh' }));
    resolveStale(DUAL);
    await screen.findByLabelText('Host');
    expect(screen.queryByLabelText('Transcription engine')).toBeNull();
    expect(screen.getByLabelText('Host').closest('details')).toBeNull();
  });

  it('still keeps the manual fields reachable for a paired server once the disclosure is opened', async () => {
    render(SttRemoteSection);
    await screen.findByLabelText('Transcription engine');
    const manual = screen.getByText('Manual server configuration').closest('details') as HTMLDetailsElement;
    manual.open = true;
    await fireEvent.change(within(manual).getByLabelText('Port'), { target: { value: '70000' } });
    expect((await screen.findByRole('alert')).textContent).toContain('Port must be between 1 and 65535');
    expect(manual.open).toBe(true);
  });
});
