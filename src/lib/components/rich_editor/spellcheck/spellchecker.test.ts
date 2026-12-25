// @vitest-environment jsdom
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

// We can't easily mock the real dictionary in unit tests. Instead, verify
// that the wrapper behaves correctly when the underlying nspell is stubbed.
// Real-dictionary smoke-test is left to integration (running the app).

const { invokeMock, correctSpy, suggestSpy } = vi.hoisted(() => ({
  invokeMock: vi.fn(async (cmd: string) => {
    if (cmd === 'user_dict_list') return ['atenolol'];
    if (cmd === 'user_dict_add') return true;
    if (cmd === 'user_dict_remove') return true;
    return null;
  }),
  correctSpy: vi.fn((w: string) => ['cat', 'dog', 'patient'].includes(w)),
  suggestSpy: vi.fn((w: string) => (w === 'paitent' ? ['patient', 'patent'] : [])),
}));

vi.mock('@tauri-apps/api/core', () => ({
  invoke: invokeMock,
}));

vi.mock('dictionary-en/index.aff?url', () => ({ default: '/test.aff' }));
vi.mock('dictionary-en/index.dic?url', () => ({ default: '/test.dic' }));
vi.mock('./medical_terms.txt?url', () => ({ default: '/test-medical.txt' }));

vi.mock('nspell', () => ({
  default: () => ({
    correct: correctSpy,
    suggest: suggestSpy,
  }),
}));

// Stub global fetch since the wrapper fetches the dict URLs.
beforeEach(() => {
  vi.resetModules();
  invokeMock.mockReset();
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'user_dict_list') return ['atenolol'];
    if (cmd === 'user_dict_add') return true;
    if (cmd === 'user_dict_remove') return true;
    return null;
  });
  correctSpy.mockClear();
  suggestSpy.mockClear();
  vi.stubGlobal('Worker', undefined);
  vi.stubGlobal(
    'fetch',
    vi.fn(async (url: string) => ({
      ok: true,
      status: 200,
      // Return a small mock medical wordlist when the medical URL is fetched.
      text: async () =>
        url.endsWith('/test-medical.txt') ? 'lisinopril\nmetformin\namoxicillin\n' : '',
    })),
  );
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe('Spellchecker wrapper', () => {
  it('returns true before load (degraded mode)', async () => {
    const { getSpellchecker } = await import('./spellchecker');
    const s = getSpellchecker();
    expect(s.ready).toBe(false);
    expect(s.check('xxxyz')).toBe(true);
  });

  it('flags unknown words and returns suggestions after load', async () => {
    const { getSpellchecker } = await import('./spellchecker');
    const s = getSpellchecker();
    await s.load();
    expect(s.ready).toBe(true);
    expect(s.check('cat')).toBe(true);
    expect(s.check('paitent')).toBe(false);
    expect(s.suggest('paitent')).toEqual(['patient', 'patent']);
  });

  it('accepts words from the persisted user dictionary', async () => {
    const { getSpellchecker } = await import('./spellchecker');
    const s = getSpellchecker();
    await s.load();
    expect(s.check('atenolol')).toBe(true); // present in mocked user_dict_list
  });

  it('addToUserDict persists and unflags the word', async () => {
    const { getSpellchecker } = await import('./spellchecker');
    const s = getSpellchecker();
    await s.load();
    expect(s.check('zzznewword')).toBe(false);
    await s.addToUserDict('zzznewword');
    expect(s.check('zzznewword')).toBe(true);
  });

  it('accepts bundled medical terms when medical mode is enabled', async () => {
    const { getSpellchecker } = await import('./spellchecker');
    const s = getSpellchecker();
    await s.load();
    expect(s.check('lisinopril')).toBe(true);
    expect(s.medicalTermCount).toBe(3);
  });

  it('setMedicalEnabled(false) re-flags medical terms', async () => {
    const { getSpellchecker } = await import('./spellchecker');
    const s = getSpellchecker();
    await s.load();
    expect(s.check('metformin')).toBe(true);
    s.setMedicalEnabled(false);
    expect(s.check('metformin')).toBe(false);
    s.setMedicalEnabled(true);
    expect(s.check('metformin')).toBe(true);
  });

  it('removeFromUserDict re-flags a previously-accepted word', async () => {
    const { getSpellchecker } = await import('./spellchecker');
    const s = getSpellchecker();
    await s.load();
    expect(s.check('atenolol')).toBe(true);
    await s.removeFromUserDict('atenolol');
    expect(s.check('atenolol')).toBe(false);
  });

  it('ignoreInSession unflags the word for the session', async () => {
    const { getSpellchecker } = await import('./spellchecker');
    const s = getSpellchecker();
    await s.load();
    expect(s.check('xxxyz')).toBe(false);
    s.ignoreInSession('xxxyz');
    expect(s.check('xxxyz')).toBe(true);
  });

  it('skips pure-numeric tokens in check/suggest without invoking nspell', async () => {
    const { getSpellchecker } = await import('./spellchecker');
    const s = getSpellchecker();
    await s.load();
    correctSpy.mockClear();
    suggestSpy.mockClear();

    expect(s.check('120')).toBe(true);
    expect(s.check('2026')).toBe(true);
    expect(s.suggest('12345')).toEqual([]);
    expect(await s.suggestAsync('20260908')).toEqual([]);
    expect(correctSpy).not.toHaveBeenCalled();
    expect(suggestSpy).not.toHaveBeenCalled();
  });

  it('accepts cleaned MEDICAL_ABBREVIATIONS (including lowercased sah)', async () => {
    const { getSpellchecker } = await import('./spellchecker');
    const s = getSpellchecker();
    await s.load();
    correctSpy.mockClear();

    expect(s.check('SAH')).toBe(true);
    expect(s.check('sah')).toBe(true);
    expect(s.check('bid')).toBe(true);
    expect(correctSpy).not.toHaveBeenCalled();
  });

  it('caches word checks and suggestions and invalidates on dictionary mutations', async () => {
    const { getSpellchecker } = await import('./spellchecker');
    const s = getSpellchecker();
    await s.load();
    correctSpy.mockClear();
    suggestSpy.mockClear();

    expect(s.check('cat')).toBe(true);
    expect(s.check('cat')).toBe(true);
    expect(correctSpy).toHaveBeenCalledTimes(1);

    expect(await s.suggestAsync('paitent', 5)).toEqual(['patient', 'patent']);
    expect(await s.suggestAsync('paitent', 5)).toEqual(['patient', 'patent']);
    expect(suggestSpy).toHaveBeenCalledTimes(1);

    // Mutation clears caches.
    s.ignoreInSession('someotherword');
    expect(s.check('cat')).toBe(true);
    expect(correctSpy).toHaveBeenCalledTimes(2);
    expect(await s.suggestAsync('paitent', 5)).toEqual(['patient', 'patent']);
    expect(suggestSpy).toHaveBeenCalledTimes(2);
  });

  it('suggests only on the failing segment of hyphenated compounds', async () => {
    const { getSpellchecker } = await import('./spellchecker');
    const s = getSpellchecker();
    await s.load();
    suggestSpy.mockClear();

    const suggestions = await s.suggestAsync('lisinopril-paitent', 5);
    expect(suggestions).toEqual(['lisinopril-patient', 'lisinopril-patent']);
    expect(suggestSpy).toHaveBeenCalledWith('paitent');
  });

  it('reloadUserWords does not trigger eager load before load() has started', async () => {
    const { getSpellchecker } = await import('./spellchecker');
    const s = getSpellchecker();
    await s.reloadUserWords();
    expect(s.ready).toBe(false);
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it('setUserWords updates user dictionary without calling listUserDict IPC', async () => {
    const { getSpellchecker } = await import('./spellchecker');
    const s = getSpellchecker();
    await s.load();
    invokeMock.mockClear();

    expect(s.check('customterm')).toBe(false);
    s.setUserWords(['atenolol', 'CustomTerm']);
    expect(invokeMock).not.toHaveBeenCalled();
    expect(s.check('customterm')).toBe(true);
    expect(s.check('CustomTerm')).toBe(true);
  });

  it('lazy-loads medical_terms.txt only when medicalEnabled is true', async () => {
    const fetchMock = vi.fn(async (url: string) => ({
      ok: true,
      status: 200,
      text: async () =>
        url === '/test-medical.txt' ? 'lisinopril\r\nmetformin\n\namoxicillin\n' : '',
    }));
    vi.stubGlobal('fetch', fetchMock);

    const { getSpellchecker } = await import('./spellchecker');
    const s = getSpellchecker();
    s.setMedicalEnabled(false);
    await s.load();

    // medical_terms.txt was NOT fetched while disabled.
    expect(s.medicalTermCount).toBe(0);
    expect(fetchMock).not.toHaveBeenCalledWith('/test-medical.txt');
    expect(s.check('lisinopril')).toBe(false);

    // Enabling later lazily loads medical_terms.txt and notifies listeners.
    const notified = new Promise<void>((resolve) => {
      s.onDictionaryChange?.(() => resolve());
    });
    s.setMedicalEnabled(true);
    await notified;

    expect(fetchMock).toHaveBeenCalledWith('/test-medical.txt');
    expect(s.medicalTermCount).toBe(3);
    expect(s.check('lisinopril')).toBe(true);
  });

  it('clears failed loadingPromise so subsequent load() retries cleanly', async () => {
    let fail = true;
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string) => {
        if (fail && url === '/test.dic') {
          return { ok: false, status: 500, text: async () => 'err' };
        }
        return {
          ok: true,
          status: 200,
          text: async () => (url === '/test-medical.txt' ? 'lisinopril\n' : ''),
        };
      }),
    );

    const { getSpellchecker } = await import('./spellchecker');
    const s = getSpellchecker();
    await expect(s.load()).rejects.toThrow(/500/);
    expect(s.ready).toBe(false);

    fail = false;
    await s.load();
    expect(s.ready).toBe(true);
  });

  it('preserves mid-load addToUserDict words when stale userListRaw resolves', async () => {
    let resolveUserList!: (words: string[]) => void;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'user_dict_list') {
        return new Promise<string[]>((resolve) => {
          resolveUserList = resolve;
        });
      }
      if (cmd === 'user_dict_add') return true;
      return null;
    });

    const { getSpellchecker } = await import('./spellchecker');
    const s = getSpellchecker();
    const loadPromise = s.load();

    // User adds a word while initial user_dict_list is still in flight.
    await s.addToUserDict('MidLoadWord');
    resolveUserList(['atenolol']);
    await loadPromise;

    expect(s.check('atenolol')).toBe(true);
    expect(s.check('midloadword')).toBe(true);
  });

  it('runs off-thread via Web Worker when Worker is available and caches batch checks & suggestions', async () => {
    const { createWorkerEngine } = await import('./spellcheck.worker');

    // Minimal in-process Worker shim backed by the real worker engine.
    class FakeWorker {
      onmessage: ((ev: MessageEvent) => void) | null = null;
      onerror: ((ev: Event) => void) | null = null;
      private engine = createWorkerEngine();
      postMessage(data: unknown) {
        void this.engine.handle(data as Parameters<typeof this.engine.handle>[0]).then((res) => {
          this.onmessage?.({ data: res } as MessageEvent);
        });
      }
      terminate() {}
    }

    vi.stubGlobal('Worker', FakeWorker as unknown as typeof Worker);

    const { getSpellchecker } = await import('./spellchecker');
    const s = getSpellchecker();
    await s.load();

    expect(s.ready).toBe(true);
    expect(s.usesWorker).toBe(true);
    expect(s.medicalTermCount).toBe(3);

    // Prime words via worker batch RPC.
    await s.primeWords?.(['cat', 'paitent', 'lisinopril', '12345']);
    expect(s.check('cat')).toBe(true);
    expect(s.check('paitent')).toBe(false);
    expect(s.check('lisinopril')).toBe(true);
    expect(s.check('12345')).toBe(true);

    // Async suggestions run through worker and populate LRU cache.
    suggestSpy.mockClear();
    expect(await s.suggestAsync('paitent', 5)).toEqual(['patient', 'patent']);
    expect(await s.suggestAsync('paitent', 5)).toEqual(['patient', 'patent']);
    expect(suggestSpy).toHaveBeenCalledTimes(1);
  });

  it('recovers into in-thread nspell after a post-init worker crash (onerror) (#24)', async () => {
    const { createWorkerEngine } = await import('./spellcheck.worker');

    const workers: FakeWorker[] = [];
    let workerConstructions = 0;
    class FakeWorker {
      onmessage: ((ev: MessageEvent) => void) | null = null;
      onerror: ((ev: Event) => void) | null = null;
      onmessageerror: ((ev: MessageEvent) => void) | null = null;
      private engine = createWorkerEngine();
      constructor() {
        workerConstructions += 1;
        workers.push(this);
      }
      postMessage(data: unknown) {
        void this.engine.handle(data as Parameters<typeof this.engine.handle>[0]).then((res) => {
          this.onmessage?.({ data: res } as MessageEvent);
        });
      }
      terminate() {}
    }

    vi.stubGlobal('Worker', FakeWorker as unknown as typeof Worker);

    const { getSpellchecker } = await import('./spellchecker');
    const s = getSpellchecker();
    await s.load();
    expect(s.ready).toBe(true);
    expect(s.usesWorker).toBe(true);
    expect(workerConstructions).toBe(1);

    // Simulate post-init worker crash.
    workers[0].onerror?.(new Event('error'));
    expect(s.ready).toBe(false);
    expect(s.usesWorker).toBe(false);

    // Subsequent load() must NOT return a stale resolved promise; it recovers via in-thread nspell.
    await s.load();
    expect(s.ready).toBe(true);
    expect(s.usesWorker).toBe(false);
    expect(workerConstructions).toBe(1); // did not crash-loop by spawning another worker
    expect(s.check('cat')).toBe(true);
    expect(s.check('paitent')).toBe(false);
    expect(s.suggest('paitent')).toEqual(['patient', 'patent']);
  });

  it('disposes worker and settles pending RPCs on worker.onmessageerror (#24)', async () => {
    const { createWorkerEngine } = await import('./spellcheck.worker');

    const workers: FakeWorker[] = [];
    class FakeWorker {
      onmessage: ((ev: MessageEvent) => void) | null = null;
      onerror: ((ev: Event) => void) | null = null;
      onmessageerror: ((ev: MessageEvent) => void) | null = null;
      private engine = createWorkerEngine();
      constructor() {
        workers.push(this);
      }
      postMessage(data: { type: string }) {
        if (data.type === 'suggest') {
          // Simulate deserialization failure instead of answering.
          queueMicrotask(() => {
            this.onmessageerror?.(new MessageEvent('messageerror'));
          });
          return;
        }
        void this.engine.handle(data as Parameters<typeof this.engine.handle>[0]).then((res) => {
          this.onmessage?.({ data: res } as MessageEvent);
        });
      }
      terminate() {}
    }

    vi.stubGlobal('Worker', FakeWorker as unknown as typeof Worker);

    const { getSpellchecker } = await import('./spellchecker');
    const s = getSpellchecker();
    await s.load();
    expect(s.usesWorker).toBe(true);

    // suggestAsync settles cleanly (no hung promise) when onmessageerror fires.
    expect(await s.suggestAsync('paitent', 5)).toEqual([]);
    expect(s.ready).toBe(false);
    expect(workers).toHaveLength(1);

    // Recovery load() falls back to in-thread nspell.
    await s.load();
    expect(s.ready).toBe(true);
    expect(s.usesWorker).toBe(false);
    expect(await s.suggestAsync('paitent', 5)).toEqual(['patient', 'patent']);
  });
});
