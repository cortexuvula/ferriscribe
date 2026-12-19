// Pure spellcheck helpers shared between the main-thread wrapper
// (spellchecker.ts) and the same-origin Web Worker (spellcheck.worker.ts).
//
// Zero runtime `nspell` import here (type-only) so the main bundle never pulls
// in `nspell` when running in Web Worker mode.
import type nspell from 'nspell';

export type NSpellInstance = ReturnType<typeof nspell>;

/** Matches any string containing at least one Unicode letter. Pure numeric
 *  tokens (vitals, doses, lab values, years) contain no letters and are
 *  skipped so they aren't falsely flagged or sent through edit-distance search. */
export const HAS_LETTER_RE = /\p{L}/u;

/** Common medical abbreviations that Hunspell doesn't know but should never
 *  be flagged. Always lowercased for case-insensitive lookups.
 *  Note: slash forms (s/p, c/w, r/o, d/c, f/u) are omitted because WORD_RE
 *  splits on `/` and single-letter halves are already skipped by length < 2. */
export const MEDICAL_ABBREVIATIONS: ReadonlySet<string> = new Set([
  'bid', 'tid', 'qid', 'prn', 'po', 'iv', 'im', 'sc', 'sq', 'sl',
  'ac', 'pc', 'hs', 'qd', 'qod', 'qhs', 'qam', 'qpm',
  'mg', 'ml', 'cc', 'mcl', 'meq', 'mmol', 'iu', 'mcg', 'ng',
  'nacl', 'kcl', 'hctz', 'bpm', 'mmhg', 'wbc', 'rbc', 'hgb',
  'pt', 'inr', 'bmp', 'cmp', 'cbc', 'ua', 'cxr', 'ekg', 'ecg',
  'ct', 'mri', 'us', 'npo', 'od', 'os', 'ou', 'au', 'ad', 'as',
  'apap', 'ns', 'lr', 'd5w', 'd5ns',
  'sxs', 'tx', 'dx', 'hx', 'px',
  'sob', 'cp', 'loc', 'doe', 'pnd', 'orthopnea',
  'copd', 'chf', 'cad', 'pad', 'uti', 'gerd', 'pud', 'ibd', 'ibs',
  'bph', 'dvt', 'pe', 'tia', 'cva', 'sah', 'sak',
  'tsh', 't3', 't4', 'hba1c', 'esr', 'crp', 'alt', 'ast', 'alp',
  'bun', 'cr', 'egfr', 'gba',
  'ssri', 'snri', 'ace', 'arb', 'ppi', 'nsaid', 'dmard',
]);

export type WorkerRequest =
  | {
      id: number;
      type: 'init';
      affUrl: string;
      dicUrl: string;
      medicalUrl: string;
      medicalEnabled: boolean;
    }
  | { id: number; type: 'set-medical-enabled'; enabled: boolean }
  | { id: number; type: 'check-batch'; words: string[] }
  | { id: number; type: 'suggest'; word: string; max: number };

export type WorkerResponse =
  | { id: number; type: 'init-ok'; medicalTermCount: number }
  | { id: number; type: 'medical-ok'; medicalTermCount: number }
  | { id: number; type: 'check-batch-ok'; results: boolean[] }
  | { id: number; type: 'suggest-ok'; suggestions: string[] }
  | { id: number; type: 'error'; message: string };

/** Decode a Vite-emitted asset URL (either a `data:` URI inlined under
 *  assetsInlineLimit or a same-origin URL fetched via `fetch()`). Decoding
 *  `data:` URIs directly avoids `connect-src` CSP issues on `data:`. */
export async function readAssetText(url: string): Promise<string> {
  if (url.startsWith('data:')) {
    const commaIdx = url.indexOf(',');
    if (commaIdx === -1) throw new Error('Malformed data URL');
    const meta = url.slice(5, commaIdx);
    const payload = url.slice(commaIdx + 1);
    if (meta.includes(';base64')) {
      const binary = atob(payload);
      const bytes = new Uint8Array(binary.length);
      for (let i = 0; i < binary.length; i++) {
        bytes[i] = binary.charCodeAt(i);
      }
      return new TextDecoder('utf-8').decode(bytes);
    }
    return decodeURIComponent(payload);
  }
  const res = await fetch(url);
  // Check `=== false` so minimal test fetch mocks omitting `ok` still pass.
  if (res.ok === false) {
    throw new Error(`Spellcheck asset fetch failed (${res.status})`);
  }
  return res.text();
}

/** Parse a newline-delimited wordlist into `target` using `indexOf('\n')`
 *  rather than `split('\n')`, avoiding a ~100k-element intermediate array. */
export function parseWordlistIntoSet(raw: string, target: Set<string>): void {
  let start = 0;
  const len = raw.length;
  while (start < len) {
    let end = raw.indexOf('\n', start);
    if (end === -1) end = len;
    let s = start;
    let e = end;
    while (s < e && raw.charCodeAt(s) <= 32) s++;
    while (e > s && raw.charCodeAt(e - 1) <= 32) e--;
    if (e > s) {
      target.add(raw.slice(s, e));
    }
    start = end + 1;
  }
}

/** Suggest replacements for `word`, skipping pure-numeric tokens and targeting
 *  only the failing segment when a hyphenated compound has one misspelled part. */
export function suggestWithHyphenSupport(
  sp: NSpellInstance,
  word: string,
  max: number,
  checkPart: (part: string) => boolean,
): string[] {
  if (!HAS_LETTER_RE.test(word)) return [];

  if (word.includes('-')) {
    const parts = word.split('-');
    const badIndices: number[] = [];
    for (let i = 0; i < parts.length; i++) {
      const part = parts[i];
      if (part.length > 0 && HAS_LETTER_RE.test(part) && !checkPart(part)) {
        badIndices.push(i);
      }
    }
    if (badIndices.length === 1) {
      const idx = badIndices[0];
      const partSuggestions = sp.suggest(parts[idx]).slice(0, max);
      if (partSuggestions.length > 0) {
        return partSuggestions.map((replacement) => {
          const copy = parts.slice();
          copy[idx] = replacement;
          return copy.join('-');
        });
      }
    }
  }

  return sp.suggest(word).slice(0, max);
}
