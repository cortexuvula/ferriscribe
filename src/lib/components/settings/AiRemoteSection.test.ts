// @vitest-environment jsdom
import { render, screen, fireEvent, waitFor, cleanup, within } from '@testing-library/svelte';
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';
import type { RemoteAiCapabilities } from '../../api/sharing';
import type { ModelInfo } from '../../api/chat';

const mockState = vi.hoisted(() => ({
  ai_provider: 'omlx',
  ai_model: 'Qwen4-35B-A3B',
  ocr_model: null as string | null,
  translation_model: null as string | null,
  temperature: 0.2,
  lmstudio_host: 'localhost',
  lmstudio_port: 1234,
  lmstudio_disable_thinking: false,
  ollama_host: '192.168.4.37',
  ollama_port: 11435,
  ollama_disable_thinking: false,
  omlx_host: '192.168.4.37',
  omlx_port: 8001,
  omlx_disable_thinking: false,
  allow_public_endpoint: false,
  screenshot_ocr_hotkey_enabled: true,
  screenshot_ocr_hotkey: null as string | null,
}));

const mockUpdateField = vi.hoisted(() =>
  vi.fn(async (key: string, value: unknown) => {
    Object.assign(mockState, { [key]: value });
  }),
);
const mockApplyCommitted = vi.hoisted(() =>
  vi.fn((cfg: Record<string, unknown>) => {
    Object.assign(mockState, cfg);
  }),
);
const mockGetRemoteAiCapabilities = vi.hoisted(() => vi.fn<() => Promise<RemoteAiCapabilities>>());
const mockUsePairedAiProvider = vi.hoisted(() => vi.fn());
const mockPairedConnection = vi.hoisted(() => vi.fn(async () => ({ label: 'Clinic Mac' })));
const mockListModels = vi.hoisted(() => vi.fn(async (): Promise<ModelInfo[]> => []));
const mockSetActiveProvider = vi.hoisted(() => vi.fn(async () => true));
const mockReinitProviders = vi.hoisted(() => vi.fn(async () => []));
const mockGetApiKey = vi.hoisted(() => vi.fn(async (): Promise<string | null> => null));
const mockSetApiKey = vi.hoisted(() => vi.fn(async () => {}));

vi.mock('../../stores/settings.svelte', () => ({
  settings: {
    get state() {
      return mockState;
    },
    get committedState() {
      return mockState;
    },
    pendingSaves: 0,
    saveError: null,
    updateField: mockUpdateField,
    applyCommitted: mockApplyCommitted,
  },
}));

vi.mock('../../api/sharing', () => ({
  getRemoteAiCapabilities: mockGetRemoteAiCapabilities,
  usePairedAiProvider: mockUsePairedAiProvider,
  pairedConnection: mockPairedConnection,
}));

vi.mock('../../api/chat', () => ({
  listModels: mockListModels,
  setActiveProvider: mockSetActiveProvider,
  reinitProviders: mockReinitProviders,
}));

vi.mock('../../api/settings', () => ({
  testLmStudioConnection: vi.fn(async () => 'ok'),
  testOllamaConnection: vi.fn(async () => 'ok'),
  testOmlxConnection: vi.fn(async () => 'ok'),
  getApiKey: mockGetApiKey,
  setApiKey: mockSetApiKey,
}));

import AiRemoteSection from './AiRemoteSection.svelte';
import ScreenshotOcrSection from './sections/ScreenshotOcrSection.svelte';
import { remoteAi } from '../../stores/remoteAi.svelte';

function makePairedCapabilities(
  overrides: Partial<RemoteAiCapabilities> = {},
): RemoteAiCapabilities {
  return {
    paired: true,
    active_uses_paired_server: true,
    uses_paired_server: true,
    legacy_server: false,
    server_label: 'Clinic Mac',
    active_provider: 'omlx',
    default_model: 'Qwen4-35B-A3B',
    default_translation_model: 'qwen3:1.7b',
    providers: [
      {
        id: 'ollama',
        label: 'Ollama',
        proxy_port: 11435,
        available: true,
        active: false,
        running: true,
        owned_by_pairing: false,
        adoptable_from_pairing: true,
        models: [
          { id: 'qwen3:8b', name: 'qwen3:8b', model_type: 'llm', clinical: true, ocr: false },
        ],
      },
      {
        id: 'lmstudio',
        label: 'LM Studio',
        proxy_port: null,
        available: false,
        active: false,
        running: false,
        owned_by_pairing: false,
        adoptable_from_pairing: false,
        models: [],
      },
      {
        id: 'omlx',
        label: 'oMLX',
        proxy_port: 8001,
        available: true,
        active: true,
        running: true,
        owned_by_pairing: true,
        adoptable_from_pairing: false,
        models: [
          { id: 'Qwen4-35B-A3B', name: 'Qwen4-35B-A3B', model_type: 'llm', clinical: true, ocr: false },
          { id: 'GLM-OCR-bf16', name: 'GLM-OCR-bf16', model_type: 'vlm', clinical: false, ocr: true },
          { id: 'qwen3:1.7b', name: 'qwen3:1.7b', model_type: 'llm', clinical: true, ocr: false },
        ],
      },
    ],
    ocr: {
      available: true,
      provider: 'omlx',
      default_model: 'GLM-OCR-bf16',
      configured_on_server: true,
    },
    ...overrides,
  };
}

describe('AiRemoteSection', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    remoteAi.reset();
    Object.assign(mockState, {
      ai_provider: 'omlx',
      ai_model: 'Qwen4-35B-A3B',
      ocr_model: null,
      translation_model: null,
      temperature: 0.2,
      lmstudio_host: 'localhost',
      lmstudio_port: 1234,
      ollama_host: '192.168.4.37',
      ollama_port: 11435,
      omlx_host: '192.168.4.37',
      omlx_port: 8001,
    });
    mockGetRemoteAiCapabilities.mockResolvedValue(makePairedCapabilities());
    mockGetApiKey.mockResolvedValue(null);
    mockListModels.mockResolvedValue([]);
    mockSetActiveProvider.mockResolvedValue(true);
    mockReinitProviders.mockResolvedValue([]);
  });

  afterEach(cleanup);

  it('shows first-mount checking row until capabilities answer, then renders paired card with collapsed manual disclosure', async () => {
    let resolveCaps!: (caps: RemoteAiCapabilities) => void;
    mockGetRemoteAiCapabilities.mockReturnValueOnce(
      new Promise<RemoteAiCapabilities>((res) => {
        resolveCaps = res;
      }),
    );

    const { container } = render(AiRemoteSection);
    expect(screen.getByText('Checking your office server…')).toBeTruthy();

    resolveCaps(makePairedCapabilities());
    await waitFor(() => expect(screen.getByText(/Clinic Mac · Connected/)).toBeTruthy());

    // Manual server configuration disclosure stays collapsed by default.
    const manual = screen.getByText('Manual server configuration').closest('details')!;
    expect(manual.open).toBe(false);

    // Provider options annotate office server default, office server, and local/custom.
    const providerSelect = container.querySelector('#ai-provider') as HTMLSelectElement;
    const providerTexts = Array.from(providerSelect.options).map((o) => o.textContent);
    expect(providerTexts).toContain('oMLX — Office server default');
    expect(providerTexts).toContain('Ollama — Office server');
    expect(providerTexts).toContain('LM Studio — Local / custom');

    // Generation model annotates server default.
    const modelSelect = container.querySelector('#ai-model') as HTMLSelectElement;
    expect(Array.from(modelSelect.options).map((o) => o.textContent)).toContain(
      'Qwen4-35B-A3B — Office server default',
    );

    // OCR picker keeps truthful sentinel copy while annotating server OCR default.
    const ocrSelect = screen.getByLabelText('OCR / Vision Model') as HTMLSelectElement;
    expect(ocrSelect.options[0].textContent).toBe('(use generation model)');
    expect(Array.from(ocrSelect.options).map((o) => o.textContent)).toContain(
      'GLM-OCR-bf16 — Office server OCR default',
    );

    // Publishes paired state to persistent remoteAi store.
    expect(remoteAi.usesPairedServer).toBe(true);
    expect(remoteAi.serverLabel).toBe('Clinic Mac');
    expect(remoteAi.ocrMode).toBe('paired');
  });

  it('offers one-click adoption when office server configures a dedicated OCR default while client ocr_model is unset', async () => {
    render(AiRemoteSection);
    const adoptBtn = await screen.findByRole('button', { name: 'Use GLM-OCR-bf16' });
    await fireEvent.click(adoptBtn);
    expect(mockUpdateField).toHaveBeenCalledWith('ocr_model', 'GLM-OCR-bf16');
  });

  it('pairing-aware Test Connection ignores pending/missing manual key and keeps manual disclosure closed on error', async () => {
    // Hold manual getApiKey forever — paired Test Connection must never block on it.
    mockGetApiKey.mockReturnValue(new Promise(() => {}));

    const { container } = render(AiRemoteSection);
    await waitFor(() => expect(screen.getByText(/Clinic Mac · Connected/)).toBeTruthy());
    const pairedCard = container.querySelector('.paired-card') as HTMLElement;

    await fireEvent.click(within(pairedCard).getByRole('button', { name: 'Test Connection' }));
    await waitFor(() =>
      expect(
        screen.getByText('✓ Connected — Ollama (1 model), oMLX (3 models) available'),
      ).toBeTruthy(),
    );

    // Failed paired probe shows error on paired card without tearing down the card
    // or opening the collapsed manual server disclosure.
    mockGetRemoteAiCapabilities.mockRejectedValueOnce(new Error('Office server unreachable'));
    await fireEvent.click(within(pairedCard).getByRole('button', { name: 'Test Connection' }));
    await waitFor(() => expect(screen.getByText('✗ Office server unreachable')).toBeTruthy());
    expect(screen.getByText(/Clinic Mac · Connected/)).toBeTruthy();
    expect(screen.getByText('Manual server configuration').closest('details')!.open).toBe(false);
  });

  it('shows info callout for legacy v0.89.x office servers', async () => {
    mockGetRemoteAiCapabilities.mockResolvedValue(
      makePairedCapabilities({ legacy_server: true }),
    );
    render(AiRemoteSection);
    const info = await screen.findByText(/runs an older version of FerriScribe/i);
    expect(info.closest('[role="status"]')).toBeTruthy();
  });

  it('warns outside collapsed disclosures when saved ai_model or ocr_model is unavailable on the office server', async () => {
    mockState.ai_model = 'retired-clinical-model';
    mockState.ocr_model = 'retired-ocr-model';

    render(AiRemoteSection);
    const genWarn = await screen.findByText(/Choose another model above/i);
    expect(genWarn.textContent).toContain('retired-clinical-model');
    expect(genWarn.closest('details')).toBeNull();

    const ocrWarn = await screen.findByText(/no longer offers your saved OCR model/i);
    expect(ocrWarn.textContent).toContain('retired-ocr-model');
    expect(ocrWarn.closest('details')).toBeNull();
  });

  it('uses usePairedAiProvider when switching to an adoptable office-server provider', async () => {
    mockUsePairedAiProvider.mockResolvedValueOnce({
      ...mockState,
      ai_provider: 'ollama',
      ai_model: 'qwen3:8b',
      ocr_model: null,
      translation_model: null,
    });

    const { container } = render(AiRemoteSection);
    await waitFor(() => expect(screen.getByText(/Clinic Mac · Connected/)).toBeTruthy());

    await fireEvent.change(container.querySelector('#ai-provider')!, {
      target: { value: 'ollama' },
    });

    await waitFor(() =>
      expect(mockUsePairedAiProvider).toHaveBeenCalledWith('ollama', 'qwen3:8b', undefined, undefined),
    );
    expect(mockApplyCommitted).toHaveBeenCalled();
  });

  it('passes translationModel: null to usePairedAiProvider when saved translation_model is stale on the target provider', async () => {
    mockState.translation_model = 'stale-trans-model';
    mockUsePairedAiProvider.mockResolvedValueOnce({
      ...mockState,
      ai_provider: 'ollama',
      ai_model: 'qwen3:8b',
      ocr_model: null,
      translation_model: null,
    });

    const { container } = render(AiRemoteSection);
    await waitFor(() => expect(screen.getByText(/Clinic Mac · Connected/)).toBeTruthy());

    await fireEvent.change(container.querySelector('#ai-provider')!, {
      target: { value: 'ollama' },
    });

    await waitFor(() =>
      expect(mockUsePairedAiProvider).toHaveBeenCalledWith('ollama', 'qwen3:8b', undefined, null),
    );
  });

  it('surfaces outer + inner warnings when saved translation_model is unavailable and warns on specialized translation models', async () => {
    mockState.translation_model = 'retired-trans-model';
    render(AiRemoteSection);

    const outerWarn = await screen.findByText(/no longer offers your saved translation model/i);
    expect(outerWarn.textContent).toContain('retired-trans-model');
    expect(outerWarn.closest('details')).toBeNull();

    cleanup();
    mockState.translation_model = 'GLM-OCR-bf16';
    render(AiRemoteSection);
    const specializedWarn = await screen.findByText(/cannot reliably translate clinical conversations/i);
    expect(specializedWarn.textContent).toContain('GLM-OCR-bf16');
  });

  it('only labels default_translation_model as Office server default when viewing the server active provider', async () => {
    mockState.ai_provider = 'ollama';
    mockState.ai_model = 'qwen3:8b';
    mockGetRemoteAiCapabilities.mockResolvedValue(
      makePairedCapabilities({
        active_provider: 'omlx',
        default_translation_model: 'qwen3:8b',
        providers: [
          {
            id: 'ollama',
            label: 'Ollama',
            proxy_port: 11435,
            available: true,
            active: false,
            running: true,
            owned_by_pairing: true,
            adoptable_from_pairing: false,
            models: [{ id: 'qwen3:8b', name: 'qwen3:8b', clinical: true, ocr: false }],
          },
          {
            id: 'omlx',
            label: 'oMLX',
            proxy_port: 8001,
            available: true,
            active: true,
            running: true,
            owned_by_pairing: true,
            adoptable_from_pairing: false,
            models: [{ id: 'qwen3:8b', name: 'qwen3:8b', clinical: true, ocr: false }],
          },
        ],
      }),
    );

    const { container } = render(AiRemoteSection);
    await waitFor(() => expect(screen.getByText(/Clinic Mac · Connected/)).toBeTruthy());
    const transSelect = container.querySelector('#translation-model') as HTMLSelectElement;
    const optionTexts = Array.from(transSelect.options).map((o) => o.textContent);
    expect(optionTexts).toContain('qwen3:8b');
    expect(optionTexts.some((t) => t?.includes('Office server default'))).toBe(false);
  });

  it('falls back to manual provider switch when picking a Local / custom provider while paired', async () => {
    mockListModels.mockResolvedValueOnce([
      { id: 'local-lm', name: 'local-lm', provider: 'lmstudio' },
    ]);

    const { container } = render(AiRemoteSection);
    await waitFor(() => expect(screen.getByText(/Clinic Mac · Connected/)).toBeTruthy());

    await fireEvent.change(container.querySelector('#ai-provider')!, {
      target: { value: 'lmstudio' },
    });

    await waitFor(() => expect(mockUpdateField).toHaveBeenCalledWith('ai_model', 'local-lm'));
    expect(mockSetActiveProvider).toHaveBeenCalledWith('lmstudio');
    expect(mockUsePairedAiProvider).not.toHaveBeenCalled();
    expect(mockUpdateField).toHaveBeenCalledWith('ai_provider', 'lmstudio');
  });

  it('never blinks back to Checking… on subsequent Refresh', async () => {
    render(AiRemoteSection);
    await waitFor(() => expect(screen.getByText(/Clinic Mac · Connected/)).toBeTruthy());

    let resolveSecond!: (caps: RemoteAiCapabilities) => void;
    mockGetRemoteAiCapabilities.mockReturnValueOnce(
      new Promise<RemoteAiCapabilities>((res) => {
        resolveSecond = res;
      }),
    );

    await fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));
    expect(screen.queryByText('Checking your office server…')).toBeNull();
    expect(screen.getByText(/Clinic Mac · Connected · checking…/)).toBeTruthy();

    resolveSecond(makePairedCapabilities());
    await waitFor(() =>
      expect(screen.getByText(/Clinic Mac · Connected$/)).toBeTruthy(),
    );
  });

  it('hides redundant manual Test Connection on pairing-owned providers inside Manual server configuration', async () => {
    render(AiRemoteSection);
    await waitFor(() => expect(screen.getByText(/Clinic Mac · Connected/)).toBeTruthy());

    const manual = screen.getByText('Manual server configuration').closest('details')!;
    manual.open = true;
    const omlxDetails = within(manual).getByText('oMLX Server').closest('details')!;
    expect(within(omlxDetails).queryByRole('button', { name: 'Test Connection' })).toBeNull();
    expect(within(omlxDetails).getByText(/Disable thinking/)).toBeTruthy();

    // Unowned LM Studio keeps its manual Test Connection button.
    const lmDetails = within(manual).getByText('LM Studio Server').closest('details')!;
    expect(within(lmDetails).getByRole('button', { name: 'Test Connection' })).toBeTruthy();
  });

  it('ScreenshotOcrSection reflects paired office server copy when remoteAi.ocrMode is paired', () => {
    remoteAi.publish({
      usesPairedServer: true,
      serverLabel: 'Clinic Mac',
      pairedProviders: { ollama: false, lmstudio: false, omlx: true },
      effectiveModel: 'Qwen4-35B-A3B',
      ocrMode: 'paired',
      effectiveOcrProvider: 'omlx',
      effectiveOcrModel: 'GLM-OCR-bf16',
    });

    render(ScreenshotOcrSection);
    expect(screen.getByText(/paired office server \(Clinic Mac\) on your local network/i)).toBeTruthy();
    expect(screen.queryByText(/Everything stays on this machine/)).toBeNull();
  });

  it('shows local start hint (not office-served hint) when paired with a server but active provider is custom-overridden', async () => {
    mockState.ai_provider = 'ollama';
    mockState.ollama_host = 'localhost';
    mockGetRemoteAiCapabilities.mockResolvedValueOnce({
      paired: true,
      active_uses_paired_server: false,
      uses_paired_server: false,
      legacy_server: false,
      server_label: 'Clinic Mac',
      active_provider: '',
      default_model: '',
      providers: [],
      ocr: { available: false, configured_on_server: false },
    });
    mockListModels.mockRejectedValueOnce(new Error('Ollama at http://localhost:11434 is offline'));

    render(AiRemoteSection);
    expect(await screen.findByText(/Start the Ollama app/i)).toBeTruthy();
    expect(
      screen.queryByText(/This provider is served by the office server you are paired with/i),
    ).toBeNull();
  });

  it('labels a custom-overridden provider as Local / custom even when the office server advertises a proxy_port for it', async () => {
    mockGetRemoteAiCapabilities.mockResolvedValueOnce(
      makePairedCapabilities({
        providers: [
          {
            id: 'ollama',
            label: 'Ollama',
            proxy_port: 11435,
            available: false,
            active: false,
            running: false,
            owned_by_pairing: false,
            adoptable_from_pairing: false,
            models: [],
          },
          {
            id: 'lmstudio',
            label: 'LM Studio',
            proxy_port: 1235,
            available: true,
            active: false,
            running: true,
            owned_by_pairing: false,
            adoptable_from_pairing: false,
            models: [{ id: 'office-lm', name: 'office-lm', clinical: true, ocr: false }],
          },
          {
            id: 'omlx',
            label: 'oMLX',
            proxy_port: 8001,
            available: true,
            active: true,
            running: true,
            owned_by_pairing: true,
            adoptable_from_pairing: false,
            models: [
              { id: 'Qwen4-35B-A3B', name: 'Qwen4-35B-A3B', model_type: 'llm', clinical: true, ocr: false },
            ],
          },
        ],
      }),
    );
    mockListModels.mockResolvedValueOnce([
      { id: 'my-custom-lm', name: 'my-custom-lm', provider: 'lmstudio' },
    ]);

    const { container } = render(AiRemoteSection);
    await waitFor(() => expect(screen.getByText(/Clinic Mac · Connected/)).toBeTruthy());

    const providerSelect = container.querySelector('#ai-provider') as HTMLSelectElement;
    const providerTexts = Array.from(providerSelect.options).map((o) => o.textContent);
    expect(providerTexts).toContain('Ollama — Local / custom');
    expect(providerTexts).toContain('LM Studio — Local / custom');
    expect(providerTexts).toContain('oMLX — Office server default');
    // Custom-overridden offline Ollama must not display an office-server offline hint.
    expect(screen.queryByText(/Ollama: Currently offline on the office server/)).toBeNull();

    // Selecting custom-overridden LM Studio routes via manual switch, never usePairedAiProvider.
    await fireEvent.change(providerSelect, { target: { value: 'lmstudio' } });
    await waitFor(() => expect(mockUpdateField).toHaveBeenCalledWith('ai_model', 'my-custom-lm'));
    expect(mockUsePairedAiProvider).not.toHaveBeenCalled();
  });
});

describe('AiRemoteSection concurrency hints with only Tauri IPC mocked', () => {
  let ui: typeof import('@testing-library/svelte/pure');
  let Component: typeof AiRemoteSection;
  let settings: typeof import('../../stores/settings.svelte').settings;
  let providerBusy: typeof import('../../stores/providerBusy.svelte').providerBusy;
  let remote: typeof remoteAi;
  let defaults: typeof settings.state;
  const ipc = vi.fn();
  let caps: RemoteAiCapabilities;
  const privateContent = ['SYNTHETIC-PATIENT-U7', 'SYNTHETIC-TRANSCRIPT-U7', 'SYNTHETIC-SOAP-U7'];

  beforeAll(async () => {
    // Keep the older interaction tests' mocks isolated. This module graph uses
    // real settings, API wrappers, hint helpers, busy store, and child components.
    vi.resetModules();
    vi.doUnmock('../../stores/settings.svelte');
    vi.doUnmock('../../api/sharing');
    vi.doUnmock('../../api/chat');
    vi.doUnmock('../../api/settings');
    vi.doMock('@tauri-apps/api/core', () => ({ invoke: ipc }));
    ui = await import('@testing-library/svelte/pure');
    ({ default: Component } = await import('./AiRemoteSection.svelte'));
    ({ settings } = await import('../../stores/settings.svelte'));
    ({ providerBusy } = await import('../../stores/providerBusy.svelte'));
    ({ remoteAi: remote } = await import('../../stores/remoteAi.svelte'));
    defaults = { ...settings.state };
  });

  beforeEach(() => {
    providerBusy.reset();
    remote.reset();
    settings.applyCommitted({ ...defaults, ai_model: 'general-model' });
    caps = makePairedCapabilities();
    ipc.mockReset();
    ipc.mockImplementation(async (command: string) => {
      switch (command) {
        case 'get_remote_ai_capabilities':
          return {
            ...caps,
            patient: privateContent[0],
            transcript: privateContent[1],
            soap_note: privateContent[2],
          };
        case 'get_api_key':
          return null;
        case 'list_models':
          return [{ id: 'general-model', name: 'general-model', provider: settings.state.ai_provider }];
        default:
          throw new Error(`Unexpected IPC command: ${command}`);
      }
    });
  });

  afterEach(() => {
    ui.cleanup();
    providerBusy.reset();
    remote.reset();
  });

  it.each([
    { provider: 'ollama', paired: false, copy: ['OLLAMA_NUM_PARALLEL', '2–4', 'OLLAMA_MAX_LOADED_MODELS', 'at least 2', 'OCR or translation'] },
    { provider: 'ollama', paired: true, copy: ['OLLAMA_NUM_PARALLEL', 'OLLAMA_MAX_LOADED_MODELS'] },
    { provider: 'lmstudio', paired: false, copy: ['LM Studio server settings', 'concurrent request handling', 'parallel prediction slots', 'small model loaded'] },
    { provider: 'lmstudio', paired: true, copy: ['LM Studio server settings', 'parallel prediction slots'] },
    { provider: 'omlx', paired: false, copy: ['oMLX', 'continuous batching', 'available memory', 'reduce context length'] },
    { provider: 'omlx', paired: true, copy: ['oMLX', 'continuous batching', 'available memory'] },
    { provider: ' OLLAMA ', paired: false, copy: ['OLLAMA_NUM_PARALLEL', 'OLLAMA_MAX_LOADED_MODELS'] },
    { provider: 'future-provider', paired: true, copy: ['concurrent request settings', 'available memory'] },
  ])('shows and dismisses PHI-free hints for $provider (paired=$paired)', async ({ provider, paired, copy }) => {
    settings.applyCommitted({ ...defaults, ai_provider: provider, ai_model: 'general-model' });
    caps = makePairedCapabilities({
      paired,
      active_uses_paired_server: paired,
      uses_paired_server: paired,
      active_provider: provider === 'ollama' || provider === 'lmstudio' || provider === 'omlx'
        ? provider
        : '',
      default_model: 'general-model',
      providers: [],
      ocr: { available: false, configured_on_server: false },
    });

    const { container } = ui.render(Component);
    await ui.screen.findByLabelText('AI Provider');
    expect(providerBusy.hasHint(provider)).toBe(false);
    expect(ui.screen.queryByRole('button', { name: 'Dismiss' })).toBeNull();
    expect(container.querySelector('.callout.info')).toBeNull();

    // A different provider's busy event must not trigger the active provider's hint.
    providerBusy.recordBusy('unselected-provider', 'busy_retry');
    await ui.waitFor(() => expect(ui.screen.queryByRole('button', { name: 'Dismiss' })).toBeNull());

    providerBusy.recordBusy(provider, 'busy_retry');
    const dismiss = await ui.screen.findByRole('button', { name: 'Dismiss' });
    const callout = dismiss.closest('[role="status"]')!;
    expect(callout.classList.contains('info')).toBe(true);
    expect(callout.closest('details')).toBeNull();
    for (const text of copy) expect(callout.textContent).toContain(text);
    expect(callout.textContent).toContain(paired ? 'on the office server' : 'on this machine');
    expect(callout.textContent).not.toContain(paired ? 'on this machine' : 'on the office server');
    for (const text of privateContent) expect(container.textContent).not.toContain(text);

    await ui.fireEvent.click(dismiss);
    expect(providerBusy.hasHint(provider)).toBe(false);
    expect(ui.screen.queryByRole('button', { name: 'Dismiss' })).toBeNull();
    providerBusy.recordBusy(provider, 'slow_start');
    await ui.waitFor(() => {
      expect(providerBusy.hasHint(provider)).toBe(false);
      expect(ui.screen.queryByRole('button', { name: 'Dismiss' })).toBeNull();
    });
    ui.cleanup();
    ui.render(Component);
    await ui.screen.findByLabelText('AI Provider');
    expect(ui.screen.queryByRole('button', { name: 'Dismiss' })).toBeNull();
  });
});
