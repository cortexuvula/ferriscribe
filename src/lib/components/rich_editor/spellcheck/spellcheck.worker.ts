// Same-origin module Web Worker for nspell + bundled medical wordlist.
//
// Keeps Hunspell affix expansion (~123k entries), medical wordlist parsing
// (~97k entries), and edit-distance-2 suggestion search off the UI main thread.
//
// CSP safety: instantiated via `new Worker(new URL('./spellcheck.worker.ts', import.meta.url), { type: 'module' })`
// so Vite emits a same-origin `'self'` asset — never a `blob:` URL.
//
// PHI safety: this worker performs no logging and never includes word content
// in error messages.
import nspell from 'nspell';
import {
  HAS_LETTER_RE,
  MEDICAL_ABBREVIATIONS,
  parseWordlistIntoSet,
  readAssetText,
  suggestWithHyphenSupport,
  type NSpellInstance,
  type WorkerRequest,
  type WorkerResponse,
} from './spellcheck_core';

/** Stateful spellcheck engine run inside the Web Worker (also exported so
 *  unit tests can exercise worker message handling directly). */
export function createWorkerEngine() {
  let sp: NSpellInstance | null = null;
  const medicalWords = new Set<string>();
  let medicalEnabled = true;
  let medicalLoaded = false;
  let medicalUrl = '';
  let medicalLoadingPromise: Promise<void> | null = null;

  async function ensureMedicalLoaded(): Promise<void> {
    if (medicalLoaded || !medicalUrl) return;
    if (medicalLoadingPromise) return medicalLoadingPromise;
    medicalLoadingPromise = (async () => {
      try {
        const raw = await readAssetText(medicalUrl);
        parseWordlistIntoSet(raw, medicalWords);
        medicalLoaded = true;
      } catch {
        // Degrade gracefully when optional medical wordlist cannot load.
      } finally {
        medicalLoadingPromise = null;
      }
    })();
    return medicalLoadingPromise;
  }

  function checkSingle(word: string): boolean {
    if (!sp) return true;
    if (!HAS_LETTER_RE.test(word)) return true;
    const lower = word.toLowerCase();
    if (medicalEnabled && medicalWords.has(lower)) return true;
    if (MEDICAL_ABBREVIATIONS.has(lower)) return true;
    if (/[a-z][A-Z]/.test(word)) {
      const parts = word.split(/(?=[A-Z])/).filter((p) => p.length > 0);
      if (parts.length > 1) {
        return parts.every((part) => {
          if (!HAS_LETTER_RE.test(part)) return true;
          const pLower = part.toLowerCase();
          if (medicalEnabled && medicalWords.has(pLower)) return true;
          if (MEDICAL_ABBREVIATIONS.has(pLower)) return true;
          return sp!.correct(part);
        });
      }
    }
    return sp.correct(word);
  }

  function checkWordWithHyphens(word: string): boolean {
    if (!HAS_LETTER_RE.test(word)) return true;
    if (checkSingle(word)) return true;
    if (word.includes('-')) {
      const parts = word.split('-').filter((p) => p.length > 0);
      if (parts.length === 0) return true;
      return parts.every((part) => checkSingle(part));
    }
    return false;
  }

  async function handle(req: WorkerRequest): Promise<WorkerResponse> {
    switch (req.type) {
      case 'init': {
        medicalEnabled = req.medicalEnabled;
        medicalUrl = req.medicalUrl;
        const [affText, dicText] = await Promise.all([
          readAssetText(req.affUrl),
          readAssetText(req.dicUrl),
          medicalEnabled ? ensureMedicalLoaded() : Promise.resolve(),
        ]);
        sp = nspell(affText, dicText);
        return { id: req.id, type: 'init-ok', medicalTermCount: medicalWords.size };
      }
      case 'set-medical-enabled': {
        medicalEnabled = req.enabled;
        if (medicalEnabled && !medicalLoaded) {
          await ensureMedicalLoaded();
        }
        return { id: req.id, type: 'medical-ok', medicalTermCount: medicalWords.size };
      }
      case 'check-batch': {
        const results = new Array<boolean>(req.words.length);
        for (let i = 0; i < req.words.length; i++) {
          results[i] = checkWordWithHyphens(req.words[i]);
        }
        return { id: req.id, type: 'check-batch-ok', results };
      }
      case 'suggest': {
        if (!sp) return { id: req.id, type: 'suggest-ok', suggestions: [] };
        const suggestions = suggestWithHyphenSupport(sp, req.word, req.max, checkSingle);
        return { id: req.id, type: 'suggest-ok', suggestions };
      }
    }
  }

  return { handle };
}

interface WorkerScopeLike {
  postMessage(message: WorkerResponse): void;
  onmessage: ((event: MessageEvent<WorkerRequest>) => void) | null;
}

// Attach message listener ONLY when executing inside a real Dedicated Worker
// (never when imported in Vitest).
const isWorkerContext =
  typeof window === 'undefined' &&
  typeof self !== 'undefined' &&
  typeof (self as unknown as Partial<WorkerScopeLike>).postMessage === 'function';

if (isWorkerContext) {
  const scope = self as unknown as WorkerScopeLike;
  const engine = createWorkerEngine();
  scope.onmessage = (event: MessageEvent<WorkerRequest>) => {
    const req = event.data;
    engine
      .handle(req)
      .then((res) => scope.postMessage(res))
      .catch(() => {
        scope.postMessage({
          id: req.id,
          type: 'error',
          message: 'Spellcheck worker operation failed',
        });
      });
  };
}
