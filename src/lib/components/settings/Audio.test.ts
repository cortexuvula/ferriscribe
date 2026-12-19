// @vitest-environment jsdom
import { render, screen, fireEvent, waitFor, cleanup, within } from '@testing-library/svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import Audio from './Audio.svelte';
import CohereLocalSection from './CohereLocalSection.svelte';
import { listen } from '@tauri-apps/api/event';
import { remoteStt } from '../../stores/remoteStt.svelte';

const state = vi.hoisted(() => ({
  language: 'en-US', input_device: null, stt_mode: 'local', whisper_model: 'tiny',
  local_stt_engine: 'whisper', cohere_model: 'cohere-transcribe-2.0',
  max_speakers: 3, diarize: false, diarization_streaming: true,
  diarization_llm_refine: false, diarization_role_labels: false,
  sample_rate: 44100, auto_generate_soap: false,
  stt_remote_host: 'localhost', stt_remote_port: 8080, stt_remote_model: 'whisper-1',
  stt_remote_engine: null as 'whisper' | 'cohere' | null,
}));
/** Not the paired office server by default — every pre-existing test
 *  exercises the standalone / custom-override remote workflow. */
const capabilities = vi.hoisted(() => vi.fn<() => Promise<unknown>>(async () => ({
  uses_paired_server: false, legacy_server: false, active_engine: '', engines: [],
})));
const pairedConnection = vi.hoisted(() => vi.fn(async () => null));
const updateField = vi.hoisted(() => vi.fn<(key: string, value: unknown) => Promise<void>>());
const download = vi.hoisted(() => vi.fn(async () => {}));
const deleteCohere = vi.hoisted(() => vi.fn(async () => {}));
const reinit = vi.hoisted(() => vi.fn(async () => {}));
const unlisten = vi.hoisted(() => vi.fn());
const listPyannote = vi.hoisted(() => vi.fn<() => Promise<Array<{ id: string; description: string; size_bytes: number; downloaded: boolean; category?: string }>>>(async () => [
  { id: 'speaker-model', description: 'Synthetic speaker model', size_bytes: 1024, downloaded: false },
]));
const listCohere = vi.hoisted(() => vi.fn(async () => [
    { id: 'cohere-transcribe-2.0', description: 'Cohere Transcribe 2.0 (2B)', size_bytes: 4300000000, downloaded: false },
    { id: 'cohere-transcribe-2.0-nano', description: 'Cohere Transcribe 2.0 Nano (450M)', size_bytes: 900000000, downloaded: true },
    { id: 'cohere-runtime-v2.0.0', description: 'Cohere runtime v2.0.0', size_bytes: 45725309, downloaded: false },
  ]));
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
vi.mock('../../api/audio', () => ({
  listAudioDevices: vi.fn(async () => [{ name: 'Synthetic microphone', is_default: true }]),
  runMicrophoneProbe: vi.fn(),
}));
vi.mock('../../api/models', () => ({
  listWhisperModels: vi.fn(async () => [{ id: 'tiny', description: 'Synthetic engine', size_bytes: 1024, downloaded: true }]),
  listPyannoteModels: listPyannote, downloadModel: download, deleteModel: deleteCohere,
  listCohereModels: listCohere,
}));
vi.mock('../../api/chat', () => ({ reinitProviders: reinit }));
vi.mock('../../api/settings', () => ({
  getApiKey: vi.fn(async () => null), setApiKey: vi.fn(), testSttRemoteConnection: vi.fn(),
}));
vi.mock('../../api/sharing', () => ({ getRemoteSttCapabilities: capabilities, pairedConnection }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => unlisten) }));
vi.mock('../../stores/toasts.svelte', () => ({ toasts: { error: vi.fn(), success: vi.fn() } }));
vi.mock('../../stores/confirm.svelte', () => ({ confirmDialog: vi.fn(async () => true) }));

beforeEach(() => {
  Object.assign(state, {
    language: 'en-US', input_device: null, stt_mode: 'local', whisper_model: 'tiny',
    local_stt_engine: 'whisper', cohere_model: 'cohere-transcribe-2.0',
    max_speakers: 3, diarize: false, diarization_streaming: true,
    diarization_llm_refine: false, diarization_role_labels: false,
    sample_rate: 44100, auto_generate_soap: false,
    stt_remote_host: 'localhost', stt_remote_port: 8080, stt_remote_model: 'whisper-1',
    stt_remote_engine: null,
  });
});

function modelRow(modelId: string): HTMLElement {
  return screen.getByText(modelId, { selector: '.model-name' }).closest('.model-row') as HTMLElement;
}

function modelButton(modelId: string, action: 'Download' | 'Delete'): HTMLButtonElement {
  return within(modelRow(modelId)).getByRole('button', { name: action }) as HTMLButtonElement;
}

async function findModelButton(modelId: string, action: 'Download' | 'Delete'): Promise<HTMLButtonElement> {
  await screen.findByText(modelId, { selector: '.model-name' });
  return modelButton(modelId, action);
}

describe('Audio focused layout', () => {
  beforeEach(() => { vi.clearAllMocks(); state.local_stt_engine = 'whisper'; state.cohere_model = 'cohere-transcribe-2.0'; });
  afterEach(cleanup);

  it('keeps microphone, language, mode and engine above advanced settings', async () => {
    render(Audio);
    await waitFor(() => expect((screen.getByLabelText('Whisper Model') as HTMLSelectElement).options.length).toBe(1));
    const advanced = screen.getByText('Advanced transcription').closest('details')!;
    expect(advanced.open).toBe(false);
    for (const label of ['Input Device', 'Transcription Language', 'Whisper Model']) {
      expect(screen.getByLabelText(label).closest('details')).toBeNull();
    }
    expect(screen.getByText('Local').closest('details')).toBeNull();
    expect(advanced.querySelector('summary')?.textContent).toContain('3 speakers');
    expect(advanced.querySelector('summary')?.textContent).toContain('44100 Hz');
    expect(advanced.querySelector('summary')?.textContent).toContain('Speaker models needed');
    expect(screen.getByLabelText('Sample Rate').closest('details')).toBe(advanced);
    expect(screen.getByLabelText(/Max speakers/).closest('details')).toBe(advanced);
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'fr-FR' } });
    expect(updateField).toHaveBeenCalledWith('language', 'fr-FR');
    advanced.open = true;
    await fireEvent.change(screen.getByLabelText('Sample Rate'), { target: { value: '16000' } });
    expect(updateField).toHaveBeenCalledWith('sample_rate', 16000);
    updateField.mockClear();
    await fireEvent.input(screen.getByLabelText(/Max speakers/), { target: { value: '4' } });
    expect(updateField).not.toHaveBeenCalled();
    await fireEvent.change(screen.getByLabelText(/Max speakers/));
    expect(updateField).toHaveBeenCalledWith('max_speakers', 4);
  });

  it('keeps download progress in the collapsed advanced summary and failures outside it', async () => {
    let rejectDownload!: (reason: Error) => void;
    download.mockImplementationOnce(() => new Promise((_resolve, reject) => { rejectDownload = reject; }));
    render(Audio);
    await screen.findByText('Synthetic speaker model');
    const advanced = screen.getByText('Advanced transcription').closest('details')!;
    advanced.open = true;
    await fireEvent.click(within(advanced).getByRole('button', { name: 'Download' }));
    advanced.open = false;
    await waitFor(() => expect(advanced.querySelector('summary')?.textContent).toContain('Downloading speaker-model'));
    rejectDownload(new Error('Synthetic download unavailable'));
    const error = await screen.findByRole('alert');
    expect(error.textContent).toContain('Synthetic download unavailable');
    expect(error.closest('details')).toBeNull();
  });

  it('shows speaker model list failures outside advanced settings', async () => {
    listPyannote.mockRejectedValueOnce(new Error('Synthetic model list unavailable'));
    render(Audio);
    const error = await screen.findByRole('alert');
    expect(error.textContent).toContain('Synthetic model list unavailable');
    expect(error.closest('details')).toBeNull();
  });

  it('retains remote engine controls and reinitializes on mode change', async () => {
    render(Audio);
    await screen.findByText('Synthetic speaker model');
    await fireEvent.click(screen.getByLabelText('Remote'));
    await waitFor(() => expect(reinit).toHaveBeenCalled());
    expect(updateField).toHaveBeenCalledWith('stt_mode', 'remote');
    // Discovery answered "not the paired server": the manual workflow stays.
    expect((await screen.findByLabelText('Host')).closest('details')).toBeNull();
    expect(screen.getByLabelText('Port')).toBeTruthy();
    expect(screen.getByLabelText('API key (optional)')).toBeTruthy();
    expect(screen.queryByLabelText('Transcription engine')).toBeNull();
    expect(screen.getByRole('button', { name: 'Test Connection' })).toBeTruthy();
  });

  // SC-5 / SC-7: the Audio pane switches the remote section between the
  // paired engine chooser and the manual workflow on the server's answer.
  it('offers the office server engines when paired, and the manual workflow when overridden', async () => {
    capabilities.mockResolvedValue({
      uses_paired_server: true, legacy_server: false, active_engine: 'whisper',
      engines: [
        { id: 'whisper', label: 'Whisper', model: 'large-v3-turbo', available: true, active: true, running: true },
        { id: 'cohere', label: 'Cohere Transcribe 2.0', model: 'cohere-transcribe-2.0', available: true, active: false, running: false },
      ],
    });
    render(Audio);
    await screen.findByText('Synthetic speaker model');
    await fireEvent.click(screen.getByLabelText('Remote'));
    await screen.findByLabelText('Transcription engine');
    expect((await screen.findByLabelText('Host')).closest('details')).not.toBeNull();

    // Editing the address turns the paired server into a custom one.
    capabilities.mockResolvedValue({
      uses_paired_server: false, legacy_server: false, active_engine: '', engines: [],
    });
    const host = screen.getByLabelText('Host') as HTMLInputElement;
    host.value = 'localhost';
    await fireEvent.change(host);
    await waitFor(() => expect(screen.queryByLabelText('Transcription engine')).toBeNull());
    expect(screen.getByLabelText('Host').closest('details')).toBeNull();
  });
});


describe('Cohere opt-in local settings', () => {
  beforeEach(() => { vi.clearAllMocks(); state.local_stt_engine = 'whisper'; });
  afterEach(() => { cleanup(); state.local_stt_engine = 'whisper'; });

  it('defaults to Whisper and persists an opt-in engine change', async () => {
    render(Audio);
    const engine = screen.getByLabelText('Local transcription engine');
    expect((engine as HTMLSelectElement).value).toBe('whisper');
    expect(screen.queryByLabelText('Cohere Model')).toBeNull();
    await fireEvent.change(engine, { target: { value: 'cohere' } });
    await waitFor(() => expect(updateField).toHaveBeenCalledWith('local_stt_engine', 'cohere'));
    await waitFor(() => expect(reinit).toHaveBeenCalled());
    expect(updateField).not.toHaveBeenCalledWith('stt_mode', expect.anything());
  });

  it('selects a Cohere model and offers runtime/model downloads and deletion', async () => {
    state.local_stt_engine = 'cohere';
    render(Audio);
    await findModelButton('cohere-runtime-v2.0.0', 'Download');
    expect(screen.queryByLabelText('Whisper Model')).toBeNull();
    await fireEvent.change(screen.getByLabelText('Cohere Model'), { target: { value: 'cohere-transcribe-2.0-nano' } });
    await waitFor(() => expect(updateField).toHaveBeenCalledWith('cohere_model', 'cohere-transcribe-2.0-nano'));
    await fireEvent.click(modelButton('cohere-runtime-v2.0.0', 'Download'));
    await waitFor(() => expect(download).toHaveBeenCalledWith('cohere-runtime-v2.0.0'));
    await waitFor(() => expect((modelButton('cohere-transcribe-2.0', 'Download') as HTMLButtonElement).disabled).toBe(false));
    await fireEvent.click(modelButton('cohere-transcribe-2.0', 'Download'));
    await waitFor(() => expect(download).toHaveBeenCalledWith('cohere-transcribe-2.0'));
    // Nano became active through the real reactive mock; switch away before deletion.
    await waitFor(() => expect((screen.getByLabelText('Cohere Model') as HTMLSelectElement).disabled).toBe(false));
    await fireEvent.change(screen.getByLabelText('Cohere Model'), { target: { value: 'cohere-transcribe-2.0' } });
    await waitFor(() => expect((modelButton('cohere-transcribe-2.0-nano', 'Delete') as HTMLButtonElement).disabled).toBe(false));
    await fireEvent.click(modelButton('cohere-transcribe-2.0-nano', 'Delete'));
    await waitFor(() => expect(deleteCohere).toHaveBeenCalledWith('cohere-transcribe-2.0-nano'));
  });
});


describe('Cohere language and deletion guards', () => {
  beforeEach(() => { vi.clearAllMocks(); state.local_stt_engine = 'whisper'; state.stt_mode = 'local'; state.language = 'en-US'; state.cohere_model = 'cohere-transcribe-2.0'; });
  afterEach(() => { cleanup(); state.local_stt_engine = 'whisper'; state.language = 'en-US'; state.stt_mode = 'local'; });

  it.each(['', 'hi-IN'])('refuses opt-in with incompatible saved language %s', async (language) => {
    state.language = language;
    render(Audio);
    await fireEvent.change(screen.getByLabelText('Local transcription engine'), { target: { value: 'cohere' } });
    expect(updateField).not.toHaveBeenCalledWith('local_stt_engine', 'cohere');
    expect((await screen.findByRole('alert')).textContent).toContain('Choose a supported explicit transcription language');
  });

  it('disables auto and Hindi, exposes all 14 supported languages, and explains invalid saved settings', () => {
    state.local_stt_engine = 'cohere'; state.language = '';
    render(Audio);
    const select = screen.getByLabelText('Transcription Language') as HTMLSelectElement;
    const enabled = [...select.options].filter((option) => !option.disabled);
    expect(enabled).toHaveLength(14);
    expect([...select.options].find((option) => option.value === '')?.disabled).toBe(true);
    expect([...select.options].find((option) => option.value === 'hi-IN')?.disabled).toBe(true);
    expect(screen.getByText(/Select a supported language/)).toBeTruthy();
  });

  it('disables deletion of the active Cohere model and its required runtime', async () => {
    state.local_stt_engine = 'cohere'; state.cohere_model = 'cohere-transcribe-2.0-nano';
    listCohere.mockResolvedValueOnce([
      { id: 'cohere-transcribe-2.0-nano', description: 'Nano', size_bytes: 900000000, downloaded: true },
      { id: 'cohere-runtime-v2.0.0', description: 'Runtime', size_bytes: 0, downloaded: true },
    ]);
    render(CohereLocalSection);
    const nano = await findModelButton('cohere-transcribe-2.0-nano', 'Delete');
    expect((nano as HTMLButtonElement).disabled).toBe(true);
    expect((modelButton('cohere-runtime-v2.0.0', 'Delete') as HTMLButtonElement).disabled).toBe(true);
    expect(screen.getAllByTitle('Cannot delete the active model or its required runtime — switch engines or models first')).toHaveLength(2);
    expect(deleteCohere).not.toHaveBeenCalled();
  });

  it('allows model and runtime deletion after switching away from local Cohere', async () => {
    state.stt_mode = 'remote'; state.local_stt_engine = 'cohere'; state.cohere_model = 'cohere-transcribe-2.0-nano';
    listCohere.mockResolvedValueOnce([
      { id: 'cohere-transcribe-2.0-nano', description: 'Nano', size_bytes: 900000000, downloaded: true },
      { id: 'cohere-runtime-v2.0.0', description: 'Runtime', size_bytes: 0, downloaded: true },
    ]);
    render(CohereLocalSection);
    const runtime = await findModelButton('cohere-runtime-v2.0.0', 'Delete');
    expect((runtime as HTMLButtonElement).disabled).toBe(false);
    expect((modelButton('cohere-transcribe-2.0-nano', 'Delete') as HTMLButtonElement).disabled).toBe(false);
    await fireEvent.click(runtime);
    await waitFor(() => expect(deleteCohere).toHaveBeenCalledWith('cohere-runtime-v2.0.0'));
  });
});


describe('Cohere parent transitions and cleanup', () => {
  beforeEach(() => { vi.clearAllMocks(); });
  afterEach(() => { cleanup(); listCohere.mockReset(); listCohere.mockResolvedValue([
    { id: 'cohere-transcribe-2.0', description: 'Cohere Transcribe 2.0 (2B)', size_bytes: 4300000000, downloaded: false },
    { id: 'cohere-transcribe-2.0-nano', description: 'Cohere Transcribe 2.0 Nano (450M)', size_bytes: 900000000, downloaded: true },
    { id: 'cohere-runtime-v2.0.0', description: 'Cohere runtime v2.0.0', size_bytes: 45725309, downloaded: false },
  ]); });

  it.each(['whisper', 'remote'])('keeps runtime cleanup reachable after switching to %s', async (target) => {
    state.local_stt_engine = 'cohere';
    listCohere.mockResolvedValue([
      { id: 'cohere-transcribe-2.0', description: '2B', size_bytes: 4300000000, downloaded: true },
      { id: 'cohere-runtime-v2.0.0', description: 'Runtime', size_bytes: 0, downloaded: true },
    ]);
    render(Audio);
    expect((await findModelButton('cohere-runtime-v2.0.0', 'Delete') as HTMLButtonElement).disabled).toBe(true);
    if (target === 'remote') await fireEvent.click(screen.getByLabelText('Remote'));
    else await fireEvent.change(screen.getByLabelText('Local transcription engine'), { target: { value: 'whisper' } });
    await screen.findByText('Installed Cohere Transcribe files');
    expect(target === 'remote' ? state.stt_mode : state.local_stt_engine).toBe(target);
    const button = modelButton('cohere-runtime-v2.0.0', 'Delete') as HTMLButtonElement;
    await waitFor(() => expect(button.disabled).toBe(false));
    await fireEvent.click(button);
    await waitFor(() => expect(deleteCohere).toHaveBeenCalledWith('cohere-runtime-v2.0.0'));
    expect(modelButton('cohere-transcribe-2.0', 'Delete')).toBeTruthy();
  });

  it('ignores another selection while its provider rebuild is busy', async () => {
    state.local_stt_engine = 'cohere';
    let finish!: () => void;
    reinit.mockImplementationOnce(() => new Promise<void>((resolve) => { finish = resolve; }));
    render(Audio);
    const select = screen.getByLabelText('Cohere Model') as HTMLSelectElement;
    await waitFor(() => expect(select.disabled).toBe(false));
    await fireEvent.change(select, { target: { value: 'cohere-transcribe-2.0-nano' } });
    await waitFor(() => expect(select.disabled).toBe(true));
    await fireEvent.change(select, { target: { value: 'cohere-transcribe-2.0' } });
    expect(updateField.mock.calls.filter(([key]) => key === 'cohere_model')).toHaveLength(1);
    expect(state.cohere_model).toBe('cohere-transcribe-2.0-nano');
    expect(reinit).toHaveBeenCalledTimes(1);
    finish();
    await waitFor(() => expect(select.disabled).toBe(false));
  });

  it('updates active model guards reactively and disables selection during an action', async () => {
    state.local_stt_engine = 'cohere';
    listCohere.mockResolvedValue([
      { id: 'cohere-transcribe-2.0', description: '2B', size_bytes: 4300000000, downloaded: true },
      { id: 'cohere-transcribe-2.0-nano', description: 'Nano', size_bytes: 900000000, downloaded: true },
    ]);
    render(Audio);
    const twoB = await findModelButton('cohere-transcribe-2.0', 'Delete');
    expect((twoB as HTMLButtonElement).disabled).toBe(true);
    await fireEvent.change(screen.getByLabelText('Cohere Model'), { target: { value: 'cohere-transcribe-2.0-nano' } });
    await waitFor(() => expect(state.cohere_model).toBe('cohere-transcribe-2.0-nano'));
    await waitFor(() => expect((twoB as HTMLButtonElement).disabled).toBe(false));
    expect((modelButton('cohere-transcribe-2.0-nano', 'Delete') as HTMLButtonElement).disabled).toBe(true);
    let finish!: () => void;
    deleteCohere.mockImplementationOnce(() => new Promise<void>((resolve) => { finish = resolve; }));
    await fireEvent.click(twoB);
    await waitFor(() => expect((screen.getByLabelText('Cohere Model') as HTMLSelectElement).disabled).toBe(true));
    finish();
    await waitFor(() => expect((screen.getByLabelText('Cohere Model') as HTMLSelectElement).disabled).toBe(false));
  });
});


describe('Cohere installation status', () => {
  beforeEach(() => { vi.clearAllMocks(); state.local_stt_engine = 'cohere'; });
  afterEach(cleanup);

  it('shows a loading status until the model/runtime list resolves', async () => {
    let finish!: (models: Awaited<ReturnType<typeof listCohere>>) => void;
    listCohere.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
    render(Audio);
    expect(screen.getByRole('status').textContent).toContain('Loading Cohere runtime and models');
    expect(screen.queryByText('cohere-runtime-v2.0.0', { selector: '.model-name' })).toBeNull();
    finish([{ id: 'cohere-runtime-v2.0.0', description: 'Cohere runtime v2.0.0', size_bytes: 45725309, downloaded: false }]);
    await findModelButton('cohere-runtime-v2.0.0', 'Download');
    expect(screen.queryByText('Loading Cohere runtime and models…')).toBeNull();
  });

  it('lists the required runtime first, formats MB, and warns before recording', async () => {
    render(Audio);
    const runtime = await findModelButton('cohere-runtime-v2.0.0', 'Download');
    const row = modelRow('cohere-runtime-v2.0.0');
    expect(row.parentElement!.querySelector('.model-row')).toBe(row);
    expect(row.querySelector('button')).toBe(runtime);
    expect(row.textContent).toContain('Required · Cohere runtime v2.0.0');
    expect(row.textContent).toContain('44 MB');
    expect(row.textContent).not.toContain('0.0 GB');
    expect(screen.getByText('Cohere runtime is not installed yet — download the runtime above before recording.')).toBeTruthy();
  });

  it('omits the missing-runtime warning once the runtime is installed', async () => {
    listCohere.mockResolvedValueOnce([
      { id: 'cohere-transcribe-2.0-nano', description: 'Nano', size_bytes: 912147414, downloaded: true },
      { id: 'cohere-runtime-v2.0.0', description: 'Cohere runtime v2.0.0', size_bytes: 45725309, downloaded: true },
    ]);
    render(Audio);
    await findModelButton('cohere-runtime-v2.0.0', 'Delete');
    expect(screen.queryByText(/Cohere runtime is not installed yet/)).toBeNull();
  });
});


describe('Cohere shared model-list presentation', () => {
  beforeEach(() => { vi.clearAllMocks(); state.local_stt_engine = 'cohere'; });
  afterEach(cleanup);

  it('matches Whisper form groups and option labels', async () => {
    render(Audio);
    await findModelButton('cohere-runtime-v2.0.0', 'Download');
    const label = screen.getByText('Cohere Model', { selector: 'label' });
    expect(label.classList.contains('form-label')).toBe(true);
    expect(label.closest('.form-group')).toBeTruthy();
    expect(screen.getByText('Runtime & Model Management').classList.contains('form-label')).toBe(true);
    const select = screen.getByLabelText('Cohere Model') as HTMLSelectElement;
    expect(select.options[0].textContent?.trim()).toBe('cohere-transcribe-2.0 (4.0 GB) - not downloaded');
    expect(select.options[1].textContent?.trim()).toBe('cohere-transcribe-2.0-nano (858 MB)');
    const engine = screen.getByLabelText('Local transcription engine');
    expect(engine.closest('.form-group')).toBeTruthy();
    expect(screen.getByText('Local transcription engine', { selector: 'label' }).classList.contains('form-label')).toBe(true);
  });

  it('uses shared progress bars and blocks every other action during download', async () => {
    let finish!: () => void;
    download.mockImplementationOnce(() => new Promise<void>((resolve) => { finish = resolve; }));
    render(Audio);
    await fireEvent.click(await findModelButton('cohere-runtime-v2.0.0', 'Download'));
    await waitFor(() => expect(download).toHaveBeenCalledWith('cohere-runtime-v2.0.0'));
    for (const [event, callback] of vi.mocked(listen).mock.calls) {
      if (event === 'model-download-progress') callback({ event, id: 1, payload: { model_id: 'cohere-runtime-v2.0.0', downloaded_bytes: 50, total_bytes: 100 } });
    }
    const bar = await screen.findByRole('progressbar', { name: 'Downloading cohere-runtime-v2.0.0' });
    expect(bar.getAttribute('aria-valuenow')).toBe('50');
    expect(within(modelRow('cohere-runtime-v2.0.0')).getByText('50%')).toBeTruthy();
    expect(modelButton('cohere-transcribe-2.0', 'Download').disabled).toBe(true);
    expect(modelButton('cohere-transcribe-2.0-nano', 'Delete').disabled).toBe(true);
    expect((screen.getByLabelText('Cohere Model') as HTMLSelectElement).disabled).toBe(true);
    finish();
    await waitFor(() => expect(screen.queryByRole('progressbar', { name: 'Downloading cohere-runtime-v2.0.0' })).toBeNull());
  });
});

describe('Remote Cohere language guard', () => {
  const languageOption = (value: string) =>
    [...(screen.getByLabelText('Transcription Language') as HTMLSelectElement).options].find(
      (option) => option.value === value,
    );

  beforeEach(() => {
    vi.clearAllMocks();
    state.language = 'en-US';
    state.stt_mode = 'remote';
    state.stt_remote_engine = null;
    remoteStt.effectiveEngine = '';
    capabilities.mockResolvedValue({
      uses_paired_server: false, legacy_server: false, active_engine: '', engines: [],
    });
  });
  afterEach(() => { cleanup(); remoteStt.effectiveEngine = ''; state.stt_mode = 'local'; });

  it('disables Auto-detect and Hindi for an explicit remote Cohere choice and refuses the change', async () => {
    state.stt_remote_engine = 'cohere';
    state.language = 'hi-IN';
    // An explicit choice applies to the server it was chosen on: the
    // PAIRED office server.
    capabilities.mockResolvedValue({
      uses_paired_server: true, legacy_server: false, active_engine: 'whisper',
      engines: [
        { id: 'whisper', label: 'Whisper', model: 'large-v3-turbo', available: true, active: true, running: true },
        { id: 'cohere', label: 'Cohere Transcribe 2.0', model: 'cohere-transcribe-2.0', available: true, active: false, running: false },
      ],
    });
    render(Audio);
    await screen.findByLabelText('Transcription engine');
    expect(languageOption('')?.disabled).toBe(true);
    expect(languageOption('hi-IN')?.disabled).toBe(true);
    expect(screen.getByText(/Select a supported language/)).toBeTruthy();
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: '' } });
    const refusal = await screen.findByText(/before selecting Cohere/);
    expect(refusal.getAttribute('role')).toBe('alert');
    expect(updateField).not.toHaveBeenCalledWith('language', '');
    expect((screen.getByLabelText('Transcription Language') as HTMLSelectElement).value).toBe('hi-IN');
  });

  it('applies the same rule when the room follows a server whose own engine is Cohere', async () => {
    capabilities.mockResolvedValue({
      uses_paired_server: true, legacy_server: false, active_engine: 'cohere',
      engines: [
        { id: 'whisper', label: 'Whisper', model: 'large-v3-turbo', available: true, active: false, running: false },
        { id: 'cohere', label: 'Cohere Transcribe 2.0', model: 'cohere-transcribe-2.0', available: true, active: true, running: true },
      ],
    });
    render(Audio);
    await screen.findByText('Synthetic speaker model');
    await fireEvent.click(screen.getByLabelText('Remote'));
    await screen.findByLabelText('Transcription engine');
    expect(remoteStt.effectiveEngine).toBe('cohere');
    expect(languageOption('')?.disabled).toBe(true);
    expect(languageOption('hi-IN')?.disabled).toBe(true);
    // English itself is fine — the rule only removes the options Cohere refuses.
    expect(screen.getByText(/Cohere requires an explicit supported language/)).toBeTruthy();

    // The handler is the guard, not the disabled attribute: switching to
    // Hindi is refused and the saved language stays.
    updateField.mockClear();
    await fireEvent.change(screen.getByLabelText('Transcription Language'), { target: { value: 'hi-IN' } });
    const refusal = await screen.findByText(/before selecting Cohere/);
    expect(refusal.getAttribute('role')).toBe('alert');
    expect(updateField).not.toHaveBeenCalledWith('language', 'hi-IN');
    expect((screen.getByLabelText('Transcription Language') as HTMLSelectElement).value).toBe('en-US');
  });

  it('allows Hindi and Auto-detect again on a custom endpoint, whatever the paired preference says', async () => {
    // Chosen for the paired office server, and still saved after the user
    // moved to a server they typed in: it is no evidence about THAT server.
    state.stt_remote_engine = 'cohere';
    state.language = 'en-US';
    capabilities.mockResolvedValue({
      uses_paired_server: false, legacy_server: false, active_engine: '', engines: [],
    });
    render(Audio);
    await screen.findByText('Synthetic speaker model');
    await fireEvent.click(screen.getByLabelText('Remote'));
    await screen.findByLabelText('Host');
    expect(screen.queryByLabelText('Transcription engine')).toBeNull();
    expect(remoteStt.effectiveEngine).toBe('');
    expect(languageOption('')?.disabled).toBe(false);
    expect(languageOption('hi-IN')?.disabled).toBe(false);
  });

  it('keeps every language while the remote engine is Whisper or not established', async () => {
    render(Audio);
    await screen.findByText('Synthetic speaker model');
    await fireEvent.click(screen.getByLabelText('Remote'));
    await screen.findByLabelText('Host');
    expect(remoteStt.effectiveEngine).toBe('');
    expect(languageOption('')?.disabled).toBe(false);
    expect(languageOption('hi-IN')?.disabled).toBe(false);
  });
});

describe('Audio diarization toggle when models are missing (#12-7)', () => {
  afterEach(() => {
    cleanup();
    state.diarize = false;
  });

  it('allows turning diarization OFF when diarize is true but pyannote models are missing', async () => {
    state.diarize = true;
    render(Audio);
    await screen.findByText('Synthetic speaker model');
    const toggle = screen.getByLabelText(/Identify speakers \(diarization\)/) as HTMLInputElement;
    expect(toggle.checked).toBe(true);
    expect(toggle.disabled).toBe(false);
    expect(screen.getByText(/Uncheck to turn off speaker labels/)).toBeTruthy();

    await fireEvent.click(toggle);
    expect(updateField).toHaveBeenCalledWith('diarize', false);
  });

  it('keeps diarization toggle disabled when diarize is false and pyannote models are missing', async () => {
    state.diarize = false;
    render(Audio);
    await screen.findByText('Synthetic speaker model');
    const toggle = screen.getByLabelText(/Identify speakers \(diarization\)/) as HTMLInputElement;
    expect(toggle.checked).toBe(false);
    expect(toggle.disabled).toBe(true);
  });
});

describe('Audio Community-1 diarization models and options', () => {
  const community1Models = (downloaded: boolean) => [
    { id: 'community1-segmentation', category: 'pyannote-community1', description: 'Segmentation', size_bytes: 5_916_337, downloaded },
    { id: 'community1-embedding', category: 'pyannote-community1', description: 'Embedding', size_bytes: 26_548_751, downloaded },
    { id: 'community1-plda', category: 'pyannote-community1', description: 'PLDA', size_bytes: 133_852, downloaded },
    { id: 'community1-xvec-transform', category: 'pyannote-community1', description: 'X-vector transform', size_bytes: 134_376, downloaded },
  ];
  const legacyModels = (downloaded: boolean) => [
    { id: 'pyannote-segmentation-3.0', category: 'pyannote', description: 'Legacy seg', size_bytes: 5_983_836, downloaded },
    { id: 'pyannote-wespeaker-cam', category: 'pyannote', description: 'Legacy CAM++', size_bytes: 29_292_684, downloaded },
  ];

  beforeEach(() => {
    vi.clearAllMocks();
    state.diarize = false;
    state.diarization_streaming = true;
    state.diarization_llm_refine = false;
    state.diarization_role_labels = false;
  });

  afterEach(() => {
    cleanup();
    listPyannote.mockResolvedValue([
      { id: 'speaker-model', description: 'Synthetic speaker model', size_bytes: 1024, downloaded: false },
    ]);
  });

  it('enables diarization when ONLY pyannote-community1 models are downloaded', async () => {
    listPyannote.mockResolvedValue([...community1Models(true), ...legacyModels(false)]);
    render(Audio);
    await screen.findByTestId('community1-pack-section');
    const advanced = screen.getByText('Advanced transcription').closest('details')!;
    expect(advanced.querySelector('summary')?.textContent).toContain('Speaker models ready');
    expect(screen.getByTestId('diarization-engine-badge').textContent?.trim()).toBe('Community-1 (VBx)');

    const toggle = screen.getByLabelText(/Identify speakers \(diarization\)/) as HTMLInputElement;
    expect(toggle.disabled).toBe(false);
    expect((screen.getByLabelText(/Max speakers/) as HTMLInputElement).disabled).toBe(false);
  });

  it('toggles diarization_streaming, diarization_llm_refine, and diarization_role_labels when diarize is enabled', async () => {
    listPyannote.mockResolvedValue([...community1Models(true), ...legacyModels(false)]);
    render(Audio);
    await screen.findByTestId('community1-pack-section');
    const advanced = screen.getByText('Advanced transcription').closest('details')!;
    advanced.open = true;

    // Hidden while diarize is false
    expect(screen.queryByTestId('diarization-options')).toBeNull();

    // Turn diarize on
    await fireEvent.click(screen.getByLabelText(/Identify speakers \(diarization\)/));
    await waitFor(() => expect(updateField).toHaveBeenCalledWith('diarize', true));

    const options = await screen.findByTestId('diarization-options');
    const streaming = within(options).getByLabelText(/Live diarization during recording/) as HTMLInputElement;
    const refine = within(options).getByLabelText(/Refine speaker turn seams with local AI/) as HTMLInputElement;
    const roles = within(options).getByLabelText(/Label speakers as Clinician \/ Patient/) as HTMLInputElement;

    expect(streaming.checked).toBe(true);
    expect(refine.checked).toBe(false);
    expect(roles.checked).toBe(false);

    await fireEvent.click(streaming);
    await waitFor(() => expect(updateField).toHaveBeenCalledWith('diarization_streaming', false));

    await fireEvent.click(refine);
    await waitFor(() => expect(updateField).toHaveBeenCalledWith('diarization_llm_refine', true));

    await fireEvent.click(roles);
    await waitFor(() => expect(updateField).toHaveBeenCalledWith('diarization_role_labels', true));
  });

  it('still allows disabling diarize if all models are deleted/missing', async () => {
    state.diarize = true;
    listPyannote.mockResolvedValue([...community1Models(false), ...legacyModels(false)]);
    render(Audio);
    await screen.findByTestId('community1-pack-section');

    expect(screen.getByTestId('diarization-engine-badge').textContent?.trim()).toBe('Not installed');
    const toggle = screen.getByLabelText(/Identify speakers \(diarization\)/) as HTMLInputElement;
    expect(toggle.checked).toBe(true);
    expect(toggle.disabled).toBe(false);

    await fireEvent.click(toggle);
    await waitFor(() => expect(updateField).toHaveBeenCalledWith('diarize', false));
  });

  it('downloads only missing community1 models sequentially when clicking Download Community-1 Pack', async () => {
    const models = [
      { id: 'community1-segmentation', category: 'pyannote-community1', description: 'Segmentation', size_bytes: 5_916_337, downloaded: true },
      { id: 'community1-embedding', category: 'pyannote-community1', description: 'Embedding', size_bytes: 26_548_751, downloaded: false },
      { id: 'community1-plda', category: 'pyannote-community1', description: 'PLDA', size_bytes: 133_852, downloaded: false },
      { id: 'community1-xvec-transform', category: 'pyannote-community1', description: 'X-vector transform', size_bytes: 134_376, downloaded: true },
      ...legacyModels(false),
    ];
    listPyannote.mockResolvedValue(models);
    render(Audio);
    await screen.findByTestId('community1-pack-section');
    const advanced = screen.getByText('Advanced transcription').closest('details')!;
    advanced.open = true;

    const packButton = screen.getByRole('button', { name: 'Download Community-1 Pack' });
    await fireEvent.click(packButton);

    await waitFor(() => expect(download).toHaveBeenCalledTimes(2));
    expect(download).toHaveBeenNthCalledWith(1, 'community1-embedding');
    expect(download).toHaveBeenNthCalledWith(2, 'community1-plda');
  });
});
