// @vitest-environment jsdom
/**
 * Models — the Settings → Models pane. Focused coverage for the per-feature
 * model selects (OCR, translation): the sentinel option, option population
 * from the provider's model list, and the updateField persistence calls.
 */
import { render, screen, fireEvent, waitFor, cleanup, within } from '@testing-library/svelte';
import { describe, expect, it, vi, beforeEach, afterEach } from 'vitest';
import Models from './Models.svelte';
import { isSpecializedModelId, pickDefaultGenerationModel } from '../../utils/modelOverrides';

const ollamaModels = [
  { id: 'qwen3:8b', name: 'qwen3:8b', provider: 'ollama' },
  { id: 'qwen3:1.7b', name: 'qwen3:1.7b', provider: 'ollama' },
];

/** The oMLX listing from the field report: the OCR model sorts first. */
const omlxModels = [
  'GLM-OCR-bf16',
  'Qwen4-35B-A3B-oQ4e-mtp',
  'mlx-community--parakeet-tdt-0.6b-v2',
].map((id) => ({ id, name: id, provider: 'omlx' }));

/**
 * One table, two languages. The Rust classifier's
 * `specialized_model_ids_match_the_shared_parity_table` reads this literal
 * and asserts `is_specialized_model` against the same rows, so a
 * tokenization change on either side fails a test. JSON with `\uXXXX`
 * escapes so both sides decode identical code points: `\u212A` is `K`
 * (KELVIN SIGN), which JS lowercases to ASCII `k` — a TypeScript side that
 * lowercased BEFORE the ASCII split read `KOCR` as one unbroken token while
 * Rust, which splits first, saw `ocr`. The Rust test requires the `\u212A`
 * row to stay.
 */
const SPECIALIZED_ID_PARITY_VECTORS: [string, boolean][] = JSON.parse(String.raw`
  [
    ["GLM-OCR-bf16", true],
    ["GLM_OCR.bf16:v2", true],
    ["mlx-community--parakeet-tdt-0.6b-v2", true],
    ["all-minilm:latest", true],
    ["all-MiniLM-L6-v2", true],
    ["embeddinggemma:300m", true],
    ["EmbeddingGemma-300m", true],
    ["mxbai-embed-large-v1", true],
    ["snowflake-arctic-embed-l", true],
    ["bge-small-en-v1.5", true],
    ["bge-base-en-v1.5", true],
    ["bge-large-en-v1.5", true],
    ["bge-m3", true],
    ["e5-small", true],
    ["intfloat/e5-base-v2", true],
    ["e5-large", true],
    ["thenlper/gte-small", true],
    ["gte-base", true],
    ["gte-Qwen2-7B-instruct", true],
    ["e5-mistral-7b-instruct", true],
    ["text-embedding-3-small", true],
    ["\u212AOCR", true],
    ["\u017Focr", true],
    ["\u0130ocr", true],
    ["ocr\u0301", true],
    ["glm\u2011ocr", true],
    ["\uD83D\uDE00-whisper", true],
    ["", false],
    ["kocr", false],
    ["whi\u017Fper-large", false],
    ["\uFF2F\uFF23\uFF32-bf16", false],
    ["medgemma", false],
    ["gemma-4-E2B-it-qat-4bit", false],
    ["Qwen4-35B-A3B-oQ4e-mtp", false],
    ["llama3:8b", false],
    ["mistral", false],
    ["mistral-small-3.1-24b-instruct-2503", false],
    ["claude", false],
    ["gpt-oss", false],
    ["gpt-oss:20b", false]
  ]
`);

/** A second provider's listing: one plain chat model, no OCR model. */
const lmStudioModels = [{ id: 'lm-chat', name: 'lm-chat', provider: 'lmstudio' }];

const mockState = vi.hoisted(() => ({
  ai_provider: 'ollama',
  ai_model: 'qwen3:8b',
  ocr_model: null as string | null,
  translation_model: null as string | null,
  temperature: 0.2,
  lmstudio_host: 'localhost',
  lmstudio_port: 1234,
  lmstudio_disable_thinking: false,
  ollama_host: 'localhost',
  ollama_port: 11434,
  ollama_disable_thinking: false,
  omlx_host: 'localhost',
  omlx_port: 8000,
  omlx_disable_thinking: false,
}));

const mockUpdateField = vi.hoisted(() =>
  vi.fn(async (_key: string, _value: unknown) => {}),
);
const mockListModels = vi.hoisted(() => vi.fn(async () => ollamaModels));
const mockSetActiveProvider = vi.hoisted(() => vi.fn(async (_name: string) => true));
const mockGetRemoteAiCapabilities = vi.hoisted(() =>
  vi.fn(async () => ({
    paired: false,
    active_uses_paired_server: false,
    uses_paired_server: false,
    legacy_server: false,
    server_label: '',
    active_provider: '' as const,
    default_model: '',
    default_translation_model: null,
    providers: [],
    ocr: {
      available: false,
      provider: null,
      default_model: null,
      configured_on_server: false,
    },
  })),
);
const mockPairedConnection = vi.hoisted(() => vi.fn(async () => null));
const mockUsePairedAiProvider = vi.hoisted(() => vi.fn());

vi.mock('../../stores/settings.svelte', () => ({
  settings: { state: mockState, updateField: mockUpdateField },
}));

vi.mock('../../api/chat', () => ({
  listModels: mockListModels,
  setActiveProvider: mockSetActiveProvider,
  reinitProviders: vi.fn(async () => []),
}));

vi.mock('../../api/settings', () => ({
  testLmStudioConnection: vi.fn(async () => 'ok'),
  testOllamaConnection: vi.fn(async () => 'ok'),
  testOmlxConnection: vi.fn(async () => 'ok'),
  // Rendered child sections (ProviderServerSection) read/write keychain keys.
  getApiKey: vi.fn(async () => null),
  setApiKey: vi.fn(async () => {}),
}));

vi.mock('../../api/sharing', () => ({
  getRemoteAiCapabilities: mockGetRemoteAiCapabilities,
  pairedConnection: mockPairedConnection,
  usePairedAiProvider: mockUsePairedAiProvider,
}));

async function rendered() {
  const view = render(Models);
  // onMount fetches the model list — wait for the options to land.
  await waitFor(() =>
    expect(
      (screen.getByLabelText('Translation Model') as HTMLSelectElement).options.length
    ).toBeGreaterThan(1)
  );
  return view;
}

/**
 * An `updateField` stand-in shaped like the real store: the value lands in
 * `state` synchronously (optimistic), while the save resolves only when the
 * test drains it. `saves` is FIFO, like the store's serialized queue — with
 * the test holding the tap, so overlapping provider switches can be driven
 * through any interleaving of their saves.
 */
function deferredOptimisticSaves() {
  const saves: Array<{
    key: string;
    value: unknown;
    resolve: () => void;
    reject: (error: unknown) => void;
  }> = [];
  const updateField = vi.fn((key: string, value: unknown) => {
    Object.assign(mockState, { [key]: value });
    return new Promise<void>((resolve, reject) => saves.push({ key, value, resolve, reject }));
  });
  return { updateField, saves };
}

/**
 * A `listModels` stand-in whose response the test holds back, so a fetch
 * can be left in flight (`modelsLoading = true`) while the user acts.
 */
function deferredModelFetch() {
  const pending: Array<{
    provider: string | undefined;
    resolve: (models: typeof ollamaModels) => void;
  }> = [];
  const listModels = vi.fn(
    (provider?: string) =>
      new Promise<typeof ollamaModels>((resolve) => pending.push({ provider, resolve })),
  );
  return { listModels, pending };
}

/** Let every pending microtask run (the component's await chain). */
const settle = () => new Promise<void>((resolve) => setTimeout(resolve, 0));

async function drain(saves: Array<{ resolve: () => void }>) {
  while (saves.length) {
    saves.shift()!.resolve();
    await settle();
  }
}

describe('Models', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockState.ai_provider = 'ollama';
    mockState.ai_model = 'qwen3:8b';
    mockState.ocr_model = null;
    mockState.translation_model = null;
    // Reset, not clear: a once-implementation left unconsumed by a failed
    // test must not leak into the next one's model fetch.
    mockListModels.mockReset();
    mockListModels.mockResolvedValue(ollamaModels);
    // Same for the deferred-save stand-ins the overlap tests install.
    mockUpdateField.mockReset();
    mockUpdateField.mockImplementation(async () => {});
    mockSetActiveProvider.mockReset();
    mockSetActiveProvider.mockImplementation(async () => true);
    mockGetRemoteAiCapabilities.mockReset();
    mockGetRemoteAiCapabilities.mockResolvedValue({
      paired: false,
      active_uses_paired_server: false,
      uses_paired_server: false,
      legacy_server: false,
      server_label: '',
      active_provider: '',
      default_model: '',
      default_translation_model: null,
      providers: [],
      ocr: {
        available: false,
        provider: null,
        default_model: null,
        configured_on_server: false,
      },
    });
    mockPairedConnection.mockReset();
    mockPairedConnection.mockResolvedValue(null);
    mockUsePairedAiProvider.mockReset();
  });
  afterEach(cleanup);

  it('flags specialized model ids on id-token boundaries only', () => {
    for (const id of [
      'GLM-OCR-bf16',
      'mlx-community--parakeet-tdt-0.6b-v2',
      'mlx-community/nomic-embed-text-v1.5',
      'text-embedding-3-small',
      'bge-reranker-v2-m3',
      'whisper-large-v3-turbo',
      'Kokoro_TTS',
      'cohere-transcribe-2.0',
      'silero-vad',
      'Llama-Prompt-Guard-2-86M',
      'all-minilm:latest',
      'embeddinggemma:300m',
    ]) {
      expect(isSpecializedModelId(id), id).toBe(true);
    }
    for (const id of [
      '',
      'llama3',
      'qwen3:8b',
      'Qwen4-35B-A3B-oQ4e-mtp',
      'gpt-oss:20b',
      'Falcon-H1-Micro',
      'xocrx-8b',
      'medgemma',
      'gemma-4-E2B-it-qat-4bit',
      'mistral',
      'claude',
      'gpt-oss',
    ]) {
      expect(isSpecializedModelId(id), id).toBe(false);
    }
  });

  it('matches the shared ASCII + Unicode parity table the Rust test also reads', () => {
    for (const [id, expected] of SPECIALIZED_ID_PARITY_VECTORS) {
      expect(isSpecializedModelId(id), JSON.stringify(id)).toBe(expected);
    }
  });

  it('picks the first general-chat model, never the alphabetically-first one', () => {
    expect(pickDefaultGenerationModel(omlxModels)).toBe('Qwen4-35B-A3B-oQ4e-mtp');
    // Only specialized models offered: the first listed one is the fallback.
    expect(pickDefaultGenerationModel([{ id: 'GLM-OCR-bf16' }, { id: 'nomic-embed-text' }])).toBe(
      'GLM-OCR-bf16',
    );
    expect(pickDefaultGenerationModel([])).toBe('');
  });

  it('skips embedding-only families in an untyped listing', () => {
    expect(pickDefaultGenerationModel([{ id: 'all-minilm:latest' }, { id: 'llama3:8b' }])).toBe(
      'llama3:8b',
    );
    expect(pickDefaultGenerationModel([{ id: 'embeddinggemma:300m' }, { id: 'llama3:8b' }])).toBe(
      'llama3:8b',
    );
  });

  it('selects a general-chat model on provider switch, not the OCR model', async () => {
    const { container } = await rendered();
    mockListModels.mockResolvedValueOnce(omlxModels);
    await fireEvent.change(container.querySelector('#ai-provider')!, {
      target: { value: 'omlx' },
    });
    await waitFor(() =>
      expect(mockUpdateField).toHaveBeenCalledWith('ai_model', 'Qwen4-35B-A3B-oQ4e-mtp'),
    );
    expect(mockUpdateField).not.toHaveBeenCalledWith('ai_model', 'GLM-OCR-bf16');
  });

  describe('overlapping provider switches (optimistic state, serialized saves)', () => {
    const providerSelect = (container: HTMLElement) => container.querySelector('#ai-provider')!;
    const refreshButton = (container: HTMLElement) =>
      container.querySelector('.btn-refresh') as HTMLButtonElement;

    beforeEach(() => {
      // LM Studio offers one chat model and no OCR model; oMLX offers both.
      mockListModels.mockImplementation(async (provider?: string) =>
        provider === 'omlx' ? omlxModels : provider === 'lmstudio' ? lmStudioModels : ollamaModels,
      );
    });

    it('a switch whose save resolves late never claims the newest switch', async () => {
      const { updateField, saves } = deferredOptimisticSaves();
      mockUpdateField.mockImplementation(updateField);
      mockState.ocr_model = 'GLM-OCR-bf16';
      const { container } = await rendered();

      // Switch A → LM Studio, then — before either save lands — Switch B → oMLX.
      await fireEvent.change(providerSelect(container), { target: { value: 'lmstudio' } });
      await fireEvent.change(providerSelect(container), { target: { value: 'omlx' } });
      expect(saves.map((s) => [s.key, s.value])).toEqual([
        ['ai_provider', 'lmstudio'],
        ['ai_provider', 'omlx'],
      ]);

      // The queue drains in order: A's save, then B's, then B's model save.
      await drain(saves);

      expect(mockState.ai_provider).toBe('omlx');
      expect(mockState.ai_model).toBe('Qwen4-35B-A3B-oQ4e-mtp');
      // `GLM-OCR-bf16` is valid on the final provider (oMLX): never cleared.
      expect(mockState.ocr_model).toBe('GLM-OCR-bf16');
      expect(updateField).not.toHaveBeenCalledWith('ocr_model', null);
      expect(updateField).not.toHaveBeenCalledWith('ai_model', 'lm-chat');
      // A superseded switch must not activate its provider late either.
      expect(mockSetActiveProvider).not.toHaveBeenCalledWith('lmstudio');
      expect(mockSetActiveProvider).toHaveBeenCalledWith('omlx');
    });

    it('a switch superseded during its model save stops before clearing overrides', async () => {
      const { updateField, saves } = deferredOptimisticSaves();
      mockUpdateField.mockImplementation(updateField);
      mockState.ocr_model = 'GLM-OCR-bf16';
      const { container } = await rendered();

      await fireEvent.change(providerSelect(container), { target: { value: 'lmstudio' } });
      // A's provider save lands; A fetches LM Studio and starts saving its model.
      saves.shift()!.resolve();
      await settle();
      expect(saves.map((s) => [s.key, s.value])).toEqual([['ai_model', 'lm-chat']]);
      expect(mockSetActiveProvider).toHaveBeenCalledWith('lmstudio');

      // The user moves on to oMLX — where the OCR model IS offered — while
      // A's model save is still in flight.
      await fireEvent.change(providerSelect(container), { target: { value: 'omlx' } });
      await drain(saves);

      expect(mockState.ai_provider).toBe('omlx');
      expect(mockState.ai_model).toBe('Qwen4-35B-A3B-oQ4e-mtp');
      expect(mockState.ocr_model).toBe('GLM-OCR-bf16');
      expect(updateField).not.toHaveBeenCalledWith('ocr_model', null);
    });

    it('re-checks before each stale-override clear', async () => {
      const { updateField, saves } = deferredOptimisticSaves();
      mockUpdateField.mockImplementation(updateField);
      // Both overrides are stale on LM Studio; oMLX offers the translation one.
      mockState.ocr_model = 'qwen3:1.7b';
      mockState.translation_model = 'Qwen4-35B-A3B-oQ4e-mtp';
      const { container } = await rendered();

      await fireEvent.change(providerSelect(container), { target: { value: 'lmstudio' } });
      saves.shift()!.resolve(); // provider save
      await settle();
      saves.shift()!.resolve(); // model save
      await settle();
      // A is clearing the stale overrides, one save at a time.
      expect(saves.map((s) => s.key)).toEqual(['ocr_model']);

      // The user moves to oMLX, which offers the translation model; A's
      // first clear lands only now. It must have been A's last.
      await fireEvent.change(providerSelect(container), { target: { value: 'omlx' } });
      await drain(saves);

      expect(mockState.ai_provider).toBe('omlx');
      expect(mockState.ai_model).toBe('Qwen4-35B-A3B-oQ4e-mtp');
      expect(mockState.translation_model).toBe('Qwen4-35B-A3B-oQ4e-mtp');
      expect(updateField).not.toHaveBeenCalledWith('translation_model', null);
    });

    it("surfaces only the final switch's save failure", async () => {
      const { updateField, saves } = deferredOptimisticSaves();
      mockUpdateField.mockImplementation(updateField);
      const { container } = await rendered();

      await fireEvent.change(providerSelect(container), { target: { value: 'lmstudio' } });
      await fireEvent.change(providerSelect(container), { target: { value: 'omlx' } });
      saves.shift()!.reject(new Error('Synthetic superseded failure'));
      // The superseded switch's failure is not the user's to see — checked
      // before B's fetch runs, since that clears any shown error.
      await settle();
      expect(screen.queryByRole('alert')).toBeNull();
      await drain(saves);
      expect(screen.queryByRole('alert')).toBeNull();
      expect(mockState.ai_provider).toBe('omlx');
      expect(mockState.ai_model).toBe('Qwen4-35B-A3B-oQ4e-mtp');

      // The FINAL switch's failure is the user's to see.
      await fireEvent.change(providerSelect(container), { target: { value: 'ollama' } });
      saves.shift()!.reject(new Error('Synthetic final failure'));
      expect(await screen.findByText('Synthetic final failure')).toBeTruthy();
    });

    it('disables the refresh button while a switch is in flight', async () => {
      const { updateField, saves } = deferredOptimisticSaves();
      mockUpdateField.mockImplementation(updateField);
      const { container } = await rendered();
      expect(refreshButton(container).disabled).toBe(false);

      await fireEvent.change(providerSelect(container), { target: { value: 'lmstudio' } });
      expect(refreshButton(container).disabled).toBe(true);

      await drain(saves);
      await waitFor(() => expect(refreshButton(container).disabled).toBe(false));
    });

    it('the mount-time fetch cannot supersede a switch that started first', async () => {
      // Hold the mount-time model fetch while the user switches provider.
      let resolveMountModels!: (models: typeof ollamaModels) => void;
      mockListModels.mockReturnValueOnce(
        new Promise<typeof ollamaModels>((resolve) => {
          resolveMountModels = resolve;
        }),
      );
      const { updateField, saves } = deferredOptimisticSaves();
      mockUpdateField.mockImplementation(updateField);
      const { container } = render(Models);
      const select = await waitFor(() => {
        const el = providerSelect(container);
        expect(el).toBeTruthy();
        return el;
      });

      // The user switches provider while the mount-time fetch is still stalled …
      await fireEvent.change(select, { target: { value: 'omlx' } });
      // … and the mount-time fetch resolves while that switch is still saving.
      resolveMountModels(ollamaModels);
      await settle();
      await drain(saves);

      // The switch — not the init's fetch — must own the model selection.
      expect(mockState.ai_provider).toBe('omlx');
      expect(mockState.ai_model).toBe('Qwen4-35B-A3B-oQ4e-mtp');
    });

    describe('loading-state ownership', () => {
      type EarlierFetch = 'mount-time' | 'refresh' | 'prior switch';

      /** What the invalidated fetch answers when it finally settles. */
      const staleModels = [{ id: 'stale-model', name: 'stale-model', provider: 'ollama' }];
      const modelSelect = (container: HTMLElement) =>
        container.querySelector('#ai-model') as HTMLSelectElement;
      const optionValues = (select: HTMLSelectElement) =>
        Array.from(select.options).map((option) => option.value);

      /** Leave an EARLIER fetch in flight — one the user can switch away
       *  from — and hand back its handles along with the pending saves. */
      async function inFlightEarlierFetch(kind: EarlierFetch) {
        const fetches = deferredModelFetch();
        const saves = deferredOptimisticSaves();
        mockUpdateField.mockImplementation(saves.updateField);
        const view = kind === 'mount-time' ? render(Models) : await rendered();
        mockListModels.mockImplementation(fetches.listModels);
        if (kind === 'refresh') {
          await fireEvent.click(refreshButton(view.container));
        } else if (kind === 'prior switch') {
          await fireEvent.change(providerSelect(view.container), {
            target: { value: 'lmstudio' },
          });
          saves.saves.shift()!.resolve(); // the earlier switch's provider save
        }
        await settle();
        expect(fetches.pending.map((fetch) => fetch.provider)).toEqual([
          kind === 'prior switch' ? 'lmstudio' : 'ollama',
        ]);
        expect(modelSelect(view.container).disabled).toBe(true);
        return { container: view.container, fetches, saves };
      }

      // A switch claims the fetch token at entry, which invalidates the
      // fetch in flight — whose own cleanup then refuses to clear
      // `modelsLoading`. A switch failing BEFORE its own fetch starts must
      // still release the loading state, or the Model select and the
      // Refresh button stay stranded on "Loading models…".
      it.each([
        ['mount-time', 'provider save'],
        ['mount-time', 'provider activation'],
        ['refresh', 'provider save'],
        ['refresh', 'provider activation'],
        ['prior switch', 'provider save'],
        ['prior switch', 'provider activation'],
      ] as const)(
        'releases loading when the %s fetch is pending and the %s fails',
        async (kind, failingStep) => {
          if (failingStep === 'provider activation') {
            mockSetActiveProvider.mockImplementation(async (name: string) => {
              if (name === 'omlx') throw new Error('Synthetic provider activation failure');
              return true;
            });
          }
          const { container, fetches, saves } = await inFlightEarlierFetch(kind);

          // The user switches provider while that earlier fetch is pending …
          await fireEvent.change(providerSelect(container), { target: { value: 'omlx' } });
          const ownSave = saves.saves[saves.saves.length - 1];
          expect([ownSave.key, ownSave.value]).toEqual(['ai_provider', 'omlx']);
          // … and the switch fails before its own fetch can start.
          if (failingStep === 'provider save') {
            ownSave.reject(new Error('Synthetic provider save failure'));
          } else {
            ownSave.resolve();
          }
          await settle();

          // Loading is released as soon as the switch exits — it does not
          // wait for the fetch it invalidated, which may hang on a dead
          // server. Neither control is left on "Loading models…" …
          expect(modelSelect(container).disabled).toBe(false);
          expect(refreshButton(container).disabled).toBe(false);
          expect(modelSelect(container).textContent).not.toContain('Loading models…');
          // … and the failure, hidden behind the spinner until now, is shown.
          expect(await screen.findByText(`Synthetic ${failingStep} failure`)).toBeTruthy();

          // The invalidated fetch settles afterwards and changes nothing: it
          // neither renders its stale list …
          fetches.pending.shift()!.resolve(staleModels);
          await settle();
          expect(modelSelect(container).disabled).toBe(false);
          expect(optionValues(modelSelect(container))).not.toContain('stale-model');
          // … nor writes settings: nothing got past a provider save.
          expect(saves.updateField.mock.calls.map(([key]) => key)).not.toContain('ai_model');
        },
      );

      // The release belongs to the CURRENT switch only: a superseded switch
      // leaving the stage must not switch off the spinner of the newer one.
      it.each(['fails', 'exits'] as const)(
        'keeps the newer switch loading while the superseded switch %s',
        async (departure) => {
          const fetches = deferredModelFetch();
          const saves = deferredOptimisticSaves();
          const { container } = await rendered();
          mockListModels.mockImplementation(fetches.listModels);
          mockUpdateField.mockImplementation(saves.updateField);

          await fireEvent.change(providerSelect(container), { target: { value: 'lmstudio' } });
          await fireEvent.change(providerSelect(container), { target: { value: 'omlx' } });
          // The newer switch's save lands: it is loading the oMLX list …
          saves.saves[1].resolve();
          await settle();
          expect(fetches.pending.map((fetch) => fetch.provider)).toEqual(['omlx']);
          expect(modelSelect(container).disabled).toBe(true);

          // … while the superseded switch now leaves the stage.
          const supersededSave = saves.saves[0];
          if (departure === 'fails') {
            supersededSave.reject(new Error('Synthetic superseded failure'));
          } else {
            supersededSave.resolve();
          }
          await settle();

          // Its exit must not release the newer switch's loading state …
          expect(modelSelect(container).disabled).toBe(true);
          expect(modelSelect(container).textContent).toContain('Loading models…');
          expect(refreshButton(container).disabled).toBe(true);
          expect(screen.queryByRole('alert')).toBeNull();

          // … which the newer switch itself releases when it finishes.
          fetches.pending.shift()!.resolve(omlxModels);
          await settle();
          await drain(saves.saves);
          expect(modelSelect(container).disabled).toBe(false);
          expect(refreshButton(container).disabled).toBe(false);
          expect(mockState.ai_model).toBe('Qwen4-35B-A3B-oQ4e-mtp');
        },
      );
    });
  });

  it('keeps OCR models selectable as the OCR / Vision override', async () => {
    mockListModels.mockResolvedValue(omlxModels);
    await rendered();
    const ocr = screen.getByLabelText('OCR / Vision Model') as HTMLSelectElement;
    expect(Array.from(ocr.options).map((o) => o.value)).toContain('GLM-OCR-bf16');
  });

  it('warns outside collapsed sections when the generation model is an OCR model', async () => {
    mockState.ai_model = 'GLM-OCR-bf16';
    mockListModels.mockResolvedValue(omlxModels);
    await rendered();
    const warning = await screen.findByRole('alert');
    const text = warning.textContent?.replace(/\s+/g, ' ') ?? '';
    expect(text).toContain('GLM-OCR-bf16');
    expect(text).toContain('not a general chat model');
    expect(text).toContain('OCR / Vision Model');
    expect(warning.closest('details')).toBeNull();
  });

  it('warns when the generation model is an embedding-only model', async () => {
    mockState.ai_model = 'all-minilm:latest';
    mockListModels.mockResolvedValue([
      { id: 'all-minilm:latest', name: 'all-minilm:latest', provider: 'ollama' },
      ollamaModels[0],
    ]);
    await rendered();
    const warning = await screen.findByRole('alert');
    const text = warning.textContent?.replace(/\s+/g, ' ') ?? '';
    expect(text).toContain('all-minilm:latest');
    expect(text).toContain('not a general chat model');
    expect(warning.closest('details')).toBeNull();
  });

  it('shows no warning for a general chat generation model', async () => {
    await rendered();
    expect(screen.queryByRole('alert')).toBeNull();
  });

  it('keeps model options collapsed with a summary of configured overrides', async () => {
    mockState.ocr_model = 'qwen3:8b';
    mockState.translation_model = 'qwen3:1.7b';
    const { container } = await rendered();
    const options = screen.getByText('Model options').closest('details')!;
    expect(options.open).toBe(false);
    expect(options.querySelector('summary')?.textContent).toContain('OCR: qwen3:8b');
    expect(options.querySelector('summary')?.textContent).toContain('Translation: qwen3:1.7b');
    expect(container.querySelector('#ai-provider')?.closest('details')).toBeNull();
    expect(container.querySelector('#ai-model')?.closest('details')).toBeNull();
    options.open = true;
    await fireEvent.input(screen.getByLabelText(/Temperature/), { target: { value: '0.7' } });
    expect(mockUpdateField).not.toHaveBeenCalled();
    await fireEvent.change(screen.getByLabelText(/Temperature/));
    expect(mockUpdateField).toHaveBeenCalledWith('temperature', 0.7);
  });

  it('keeps all server controls reachable with the active provider first', async () => {
    const { container } = await rendered();
    const servers = screen.getByText('Server configuration').closest('details')!;
    expect(servers.open).toBe(false);
    servers.open = true;
    const summaries = Array.from(servers.querySelectorAll('.provider-section > summary'));
    expect(summaries[0].textContent).toContain('Ollama Server');
    expect(summaries).toHaveLength(3);
    for (const provider of ['ollama', 'lmstudio', 'omlx']) {
      for (const field of ['host', 'port', 'api-key']) {
        expect(container.querySelector(`#${provider}-${field}`)).toBeTruthy();
      }
    }
    expect(within(servers).getAllByText('Save key')).toHaveLength(3);
    expect(within(servers).getAllByText(/Disable thinking/)).toHaveLength(3);
  });

  it('shows model-list failures outside collapsed server configuration', async () => {
    mockListModels.mockRejectedValueOnce(new Error('Synthetic provider offline'));
    render(Models);
    const error = await screen.findByText('Synthetic provider offline');
    expect(screen.getByText('Server configuration').closest('details')!.open).toBe(false);
    expect(error.closest('details')).toBeNull();
  });

  it('keeps validation failures visible when server configuration is collapsed', async () => {
    const { container } = await rendered();
    const servers = screen.getByText('Server configuration').closest('details')!;
    servers.open = true;
    await fireEvent.change(container.querySelector('#ollama-port')!, { target: { value: '0' } });
    const error = await screen.findByRole('alert');
    servers.open = false;
    await fireEvent(servers, new Event('toggle'));
    await waitFor(() => expect(servers.open).toBe(true));
    expect(error.textContent).toContain('Port must be between 1 and 65535');
  });

  it('renders the translation-model select with the inherit sentinel first', async () => {
    await rendered();
    const select = screen.getByLabelText('Translation Model') as HTMLSelectElement;
    expect(select.value).toBe('');
    expect(select.options[0].textContent).toBe('(use generation model)');
    const values = Array.from(select.options).map((o) => o.value);
    expect(values).toContain('qwen3:8b');
    expect(values).toContain('qwen3:1.7b');
  });

  it('shows the configured override as selected', async () => {
    mockState.translation_model = 'qwen3:1.7b';
    await rendered();
    expect((screen.getByLabelText('Translation Model') as HTMLSelectElement).value).toBe(
      'qwen3:1.7b'
    );
  });

  it('persists a translation-model pick via updateField', async () => {
    await rendered();
    await fireEvent.change(screen.getByLabelText('Translation Model'), {
      target: { value: 'qwen3:1.7b' },
    });
    expect(mockUpdateField).toHaveBeenCalledWith('translation_model', 'qwen3:1.7b');
  });

  it('persists the sentinel choice as null (inherit the generation model)', async () => {
    mockState.translation_model = 'qwen3:1.7b';
    await rendered();
    await fireEvent.change(screen.getByLabelText('Translation Model'), {
      target: { value: '' },
    });
    expect(mockUpdateField).toHaveBeenCalledWith('translation_model', null);
  });
});
