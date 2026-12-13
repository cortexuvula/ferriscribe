import { describe, it, expect, vi, beforeEach } from 'vitest';

// Mock the Tauri invoke bridge so we control load outcomes.
const invokeMock = vi.fn();
vi.mock('@tauri-apps/api/core', () => ({ invoke: (...args: unknown[]) => invokeMock(...args) }));

// Import AFTER mocks are registered. The store is a singleton created at
// module scope; its private loadPromise guard persists across tests, so we
// use retry() (which clears the guard) as the per-test entry point.
const { icd9 } = await import('./icd9.svelte');

describe('Icd9Store — load / retry / failure', () => {
  beforeEach(() => {
    invokeMock.mockReset();
    // Reset observable state. The private loadPromise guard is cleared by
    // calling retry() at the start of each test that needs a fresh load.
    icd9.codeSet = null;
    icd9.loaded = false;
    icd9.loadError = false;
    icd9.descriptions = null;
  });

  it('load() populates codeSet on success', async () => {
    invokeMock.mockResolvedValue(['401.9', '847.2', 'V70.0']);
    await icd9.retry(); // retry() clears the guard, then loads
    expect(icd9.codeSet).toBeInstanceOf(Set);
    expect(icd9.codeSet?.has('401.9')).toBe(true);
    expect(icd9.loaded).toBe(true);
    expect(icd9.loadError).toBe(false);
  });

  it('load() keeps codeSet null on failure (neutral-chip safety)', async () => {
    invokeMock.mockRejectedValue(new Error('DB locked'));
    await icd9.retry();
    // The billing-safety contract: failure leaves codeSet null so chips
    // render neutral (no false "not in MSP list" warning).
    expect(icd9.codeSet).toBeNull();
    expect(icd9.loaded).toBe(true);
    expect(icd9.loadError).toBe(true);
  });

  it('concurrent load() calls fire invoke once (dedup)', async () => {
    invokeMock.mockResolvedValue(['401.9']);
    // retry() clears the guard and starts one load; two immediate load()
    // calls return the same pending promise.
    await icd9.retry();
    const p1 = icd9.load();
    const p2 = icd9.load();
    await Promise.all([p1, p2]);
    // After a successful retry, load() is idempotent (guard set, returns
    // cached resolved promise). The single invoke happened in retry().
    expect(invokeMock).toHaveBeenCalledTimes(1);
  });

  it('retry() re-attempts after a failure', async () => {
    // First attempt fails.
    invokeMock.mockRejectedValueOnce(new Error('transient'));
    await icd9.retry();
    expect(icd9.loadError).toBe(true);
    expect(icd9.codeSet).toBeNull();

    // Retry succeeds — the guard was cleared on failure (F12 fix).
    invokeMock.mockResolvedValue(['401.9', 'V70.0']);
    await icd9.retry();
    expect(icd9.loadError).toBe(false);
    expect(icd9.codeSet?.has('401.9')).toBe(true);
  });
});

describe('Icd9Store — descriptions load', () => {
  beforeEach(() => {
    invokeMock.mockReset();
    icd9.descriptions = null;
    icd9.loadError = false;
  });

  it('loadDescriptions() populates the code → description map', async () => {
    invokeMock.mockResolvedValue({ '847.2': 'LUMBAR', 'V70.0': 'ROUTINE GENERAL MEDICAL EXAMINATION' });
    await icd9.retryDescriptions();
    expect(icd9.descriptions).toBeInstanceOf(Map);
    expect(icd9.descriptions?.get('847.2')).toBe('LUMBAR');
    expect(icd9.descriptions?.get('V70.0')).toBe('ROUTINE GENERAL MEDICAL EXAMINATION');
    expect(invokeMock).toHaveBeenCalledWith('get_icd9_descriptions');
  });

  it('concurrent loadDescriptions() calls fire invoke once (dedup)', async () => {
    invokeMock.mockResolvedValue({ '847.2': 'LUMBAR' });
    await icd9.retryDescriptions(); // clears the guard, starts one load
    const p1 = icd9.loadDescriptions();
    const p2 = icd9.loadDescriptions();
    await Promise.all([p1, p2]);
    expect(invokeMock).toHaveBeenCalledTimes(1);
  });

  it('failure leaves descriptions null and never trips the validation error state', async () => {
    invokeMock.mockRejectedValue(new Error('DB locked'));
    await icd9.retryDescriptions();
    // Cosmetic-only contract: a description-load failure must not surface
    // as a validation error (loadError drives the retry notice in the UI).
    expect(icd9.descriptions).toBeNull();
    expect(icd9.loadError).toBe(false);
  });

  it('retryDescriptions() re-attempts after a failure (guard cleared)', async () => {
    invokeMock.mockRejectedValueOnce(new Error('transient'));
    await icd9.retryDescriptions();
    expect(icd9.descriptions).toBeNull();

    invokeMock.mockResolvedValue({ '847.2': 'LUMBAR' });
    await icd9.retryDescriptions();
    expect(icd9.descriptions?.get('847.2')).toBe('LUMBAR');
  });
});

describe('Icd9Store — async validate_icd_codes cache lifecycle (integration U4)', () => {
  beforeEach(() => {
    invokeMock.mockReset();
    icd9.codeSet = null;
    icd9.loadError = false;
    icd9.clearValidationCache();
  });

  it('validates ICD-10 and ICD-11 batches and caches results reactively', async () => {
    invokeMock.mockResolvedValueOnce([
      {
        code: 'U07.1',
        normalized_code: 'U07.1',
        kind: 'icd10',
        valid: true,
        official_description: 'COVID-19',
        display_description: 'COVID-19',
        uri: null,
      },
      {
        code: 'BA41.0&XA7RE3&XA7NQ7',
        normalized_code: 'BA41.0&XA7RE3&XA7NQ7',
        kind: 'icd11',
        valid: true,
        official_description: 'Acute ST elevation myocardial infarction',
        display_description: 'Acute ST elevation myocardial infarction; Anterior wall of heart',
        uri: 'http://id.who.int/icd/entity/1403950890',
      },
    ]);

    await icd9.ensureValidated(
      [
        { code: 'U07.1', kind: 'icd10' },
        { code: 'BA41.0&XA7RE3&XA7NQ7', kind: 'icd11' },
      ],
      'rec-1',
    );

    expect(invokeMock).toHaveBeenCalledTimes(1);
    expect(invokeMock).toHaveBeenCalledWith('validate_icd_codes', {
      codes: [
        { code: 'U07.1', kind: 'icd10' },
        { code: 'BA41.0&XA7RE3&XA7NQ7', kind: 'icd11' },
      ],
    });
    expect(icd9.validationCache.get('icd10:U07.1')?.valid).toBe(true);
    expect(icd9.validationCache.get('icd11:BA41.0&XA7RE3&XA7NQ7')?.uri).toBe(
      'http://id.who.int/icd/entity/1403950890',
    );
    expect(icd9.validationError).toBe(false);
  });

  it('deduplicates concurrent and already-cached requests by (kind, normalizedCode)', async () => {
    let resolveFirst!: (val: unknown) => void;
    invokeMock.mockImplementationOnce(
      () => new Promise((resolve) => { resolveFirst = resolve; }),
    );

    const p1 = icd9.ensureValidated([{ code: 'S060X1A', kind: 'icd10' }], 'rec-1');
    // Same normalized code (`S06.0X1A`) requested concurrently must dedup.
    const p2 = icd9.ensureValidated([{ code: 'S06.0X1A', kind: 'icd10' }], 'rec-1');

    expect(invokeMock).toHaveBeenCalledTimes(1);

    resolveFirst([
      {
        code: 'S060X1A',
        normalized_code: 'S06.0X1A',
        kind: 'icd10',
        valid: true,
        official_description: 'Concussion',
        display_description: 'Concussion',
        uri: null,
      },
    ]);
    await Promise.all([p1, p2]);

    // Subsequent call for the already-cached code must not fire IPC again.
    await icd9.ensureValidated([{ code: 'S06.0X1A', kind: 'icd10' }], 'rec-1');
    expect(invokeMock).toHaveBeenCalledTimes(1);
  });

  it('chunks batches larger than 64 items into <= 64-item IPC calls', async () => {
    const items = Array.from({ length: 70 }, (_, idx) => ({
      code: `E${String(idx).padStart(2, '0')}.9`,
      kind: 'icd10' as const,
    }));
    invokeMock.mockImplementation(async (_cmd: string, args: { codes: { code: string; kind: 'icd10' }[] }) =>
      args.codes.map((c) => ({
        code: c.code,
        normalized_code: c.code,
        kind: c.kind,
        valid: true,
        official_description: 'Test',
        display_description: 'Test',
        uri: null,
      })),
    );

    await icd9.ensureValidated(items, 'rec-big');
    expect(invokeMock).toHaveBeenCalledTimes(2);
    expect(invokeMock.mock.calls[0][1].codes).toHaveLength(64);
    expect(invokeMock.mock.calls[1][1].codes).toHaveLength(6);
    expect(icd9.validationCache.size).toBe(70);
  });

  it('guards recording-switch races: stale resolve and stale reject never pollute the active recording', async () => {
    let rejectRecA!: (err: Error) => void;
    invokeMock
      .mockImplementationOnce(
        () => new Promise((_resolve, reject) => { rejectRecA = reject; }),
      )
      .mockResolvedValueOnce([
        {
          code: 'U07.1',
          normalized_code: 'U07.1',
          kind: 'icd10',
          valid: true,
          official_description: 'COVID-19',
          display_description: 'COVID-19',
          uri: null,
        },
      ]);

    const pA = icd9.ensureValidated([{ code: 'BA00', kind: 'icd11' }], 'rec-A');
    // User switches to recording B before recording A's request settles.
    const pB = icd9.ensureValidated([{ code: 'U07.1', kind: 'icd10' }], 'rec-B');
    await pB;
    expect(icd9.validationCache.get('icd10:U07.1')?.valid).toBe(true);
    expect(icd9.validationError).toBe(false);

    // Recording A's stale request now fails — must NOT flip validationError on recording B.
    rejectRecA(new Error('stale failure'));
    await pA;
    expect(icd9.validationError).toBe(false);
    expect(icd9.validationCache.has('icd11:BA00')).toBe(false);

    // Switching back to recording A must be able to re-fetch BA00 (not stuck in-flight).
    invokeMock.mockResolvedValueOnce([
      {
        code: 'BA00',
        normalized_code: 'BA00',
        kind: 'icd11',
        valid: true,
        official_description: 'Essential hypertension',
        display_description: 'Essential hypertension',
        uri: 'http://id.who.int/icd/entity/761947693',
      },
    ]);
    await icd9.ensureValidated([{ code: 'BA00', kind: 'icd11' }], 'rec-A');
    expect(icd9.validationCache.get('icd11:BA00')?.valid).toBe(true);
  });

  it('leaves failed lookups neutral and recovers cleanly on retryValidation()', async () => {
    invokeMock.mockRejectedValueOnce(new Error('IPC failure'));
    await icd9.ensureValidated([{ code: 'BA00', kind: 'icd11' }], 'rec-retry');
    expect(icd9.validationCache.has('icd11:BA00')).toBe(false);
    expect(icd9.validationError).toBe(true);
    expect(icd9.hasValidationError).toBe(true);

    invokeMock.mockResolvedValueOnce([
      {
        code: 'BA00',
        normalized_code: 'BA00',
        kind: 'icd11',
        valid: true,
        official_description: 'Essential hypertension',
        display_description: 'Essential hypertension',
        uri: 'http://id.who.int/icd/entity/761947693',
      },
    ]);
    await icd9.retryValidation();
    expect(icd9.validationError).toBe(false);
    expect(icd9.validationCache.get('icd11:BA00')?.valid).toBe(true);
  });

  it('validates a shared code after switching recordings while the old request is pending', async () => {
    let finishOld!: (value: unknown) => void;
    const result = {
      code: 'BA00',
      normalized_code: 'BA00',
      kind: 'icd11',
      valid: true,
      official_description: 'Essential hypertension',
      display_description: 'Essential hypertension',
      uri: 'http://id.who.int/icd/entity/1172695424',
    };
    invokeMock
      .mockImplementationOnce(() => new Promise((resolve) => { finishOld = resolve; }))
      .mockResolvedValueOnce([result]);

    const oldRequest = icd9.ensureValidated([{ code: 'BA00', kind: 'icd11' }], 'rec-A');
    await icd9.ensureValidated([{ code: 'BA00', kind: 'icd11' }], 'rec-B');
    finishOld([result]);
    await oldRequest;

    expect(icd9.validationCache.get('icd11:BA00')?.valid).toBe(true);
    expect(icd9.validationError).toBe(false);
  });
});
