/** Strip trailing `.,;:!?` from a word for length-based calculations. */
function stripTrailingPunct(word: string): string {
  return word.replace(/[.,;:!?]+$/u, '');
}

/**
 * Returns the Optimal Recognition Point index — the zero-based character
 * position that should be visually highlighted to align the word's "centre
 * of recognition" with a fixed gaze point.
 *
 * Rule (ported from legacy Python):
 *   1-3 chars → 0
 *   4-5 chars → 1
 *   6-9 chars → 2
 *   10+ chars → 3
 */
export function orpIndex(word: string): number {
  const len = stripTrailingPunct(word).length;
  if (len <= 3) return 0;
  if (len <= 5) return 1;
  if (len <= 9) return 2;
  return 3;
}

export type TokenKind = 'word' | 'clause' | 'sentence' | 'header';

export interface Token {
  word: string;
  kind: TokenKind;
}

/** Milliseconds per word at the given WPM. Legacy formula: 60_000 / wpm. */
export function baseDelayMs(wpm: number): number {
  return Math.round(60_000 / wpm);
}

/**
 * Delay to render the given token. Variable timing matches the legacy Python:
 *   word     → 1.0 × base
 *   clause   → 1.5 × base  (trailing `,;:`)
 *   sentence → 2.5 × base  (trailing `.!?`)
 *   header   → 3.0 × base  (a known SOAP section header)
 */
export function delayMs(token: Token, base: number): number {
  const multiplier =
    token.kind === 'header' ? 3.0 :
    token.kind === 'sentence' ? 2.5 :
    token.kind === 'clause' ? 1.5 :
    1.0;
  return Math.round(base * multiplier);
}

const SOAP_HEADER_NAMES = [
  'subjective',
  'objective',
  'assessment',
  'plan',
  'differential diagnosis',
  'follow up',
  'follow-up',
  'clinical synopsis',
];

/** Matches leading markdown emphasis (*, **, _, __) that LLMs sometimes add. */
const LEADING_EMPHASIS = /^[*_]+/u;
const TRAILING_EMPHASIS = /[*_]+$/u;

function isHeaderWord(word: string): boolean {
  const stripped = word.replace(LEADING_EMPHASIS, '').replace(TRAILING_EMPHASIS, '');
  if (!stripped.endsWith(':')) return false;
  const name = stripped.slice(0, -1).toLowerCase().trim();
  return SOAP_HEADER_NAMES.includes(name);
}

function classify(word: string): TokenKind {
  if (isHeaderWord(word)) return 'header';
  const lastChar = word[word.length - 1];
  if (lastChar === '.' || lastChar === '!' || lastChar === '?') return 'sentence';
  if (lastChar === ',' || lastChar === ';' || lastChar === ':') return 'clause';
  return 'word';
}

/** Split `text` into whitespace-separated tokens, each classified by trailing punctuation. */
export function tokenize(text: string): Token[] {
  return text
    .split(/\s+/u)
    .filter((w) => w.length > 0)
    .map((word) => ({ word, kind: classify(word) }));
}

/** Supported ICD code systems (wire/storage vocabulary). */
export type IcdCodeKind = 'icd9' | 'icd10' | 'icd11';

// Strict shared syntax grammars (parity with `crates/core/src/icd/mod.rs`
// and `crates/processing/src/soap_generator/postprocess.rs`).
const ICD9_STRICT_RE = /^(?:\d{1,3}(?:\.\d{1,2})?|[VE]\d{2,3}(?:\.\d{1,2})?|\d{2}[A-Z])$/;
const ICD10_CANONICAL_RE = /^[A-Z](?:[0-9][0-9A-Z]|A[0-9])(?:\.[0-9A-Z]{1,4})?$/;
const ICD10_DOTLESS_RE = /^[A-Z](?:[0-9][0-9A-Z]|A[0-9])[0-9A-Z]{1,4}$/;
const ICD11_STEM_RE = /^[1-9A-HJ-NP-WYZ][A-HJ-NP-Z][0-9][0-9A-HJ-NP-Z](?:\.[0-9A-HJ-NP-Z]{1,2})?$/;
const ICD11_EXT_RE = /^X[0-9A-HJ-NP-Z]{3,6}(?:\.[0-9A-HJ-NP-Z]+)?$/;

/**
 * Normalize an ICD-10-CM code to its canonical uppercase dotted form
 * (e.g. `u07.1` -> `U07.1`, dotless `S060X1A` -> `S06.0X1A`).
 */
export function normalizeIcd10Code(raw: string): string {
  const s = raw.trim().toUpperCase();
  if (!s.includes('.') && s.length >= 4 && s.length <= 7 && ICD10_DOTLESS_RE.test(s)) {
    return `${s.slice(0, 3)}.${s.slice(3)}`;
  }
  return s;
}

/** Validate ICD-9 (BC MSP) code syntax. */
export function isValidIcd9Syntax(raw: string): boolean {
  return ICD9_STRICT_RE.test(raw.trim().toUpperCase());
}

/** Validate ICD-10-CM code syntax (dotted or dotless, including Chapter U `U07.1`). */
export function isValidIcd10Syntax(raw: string): boolean {
  return ICD10_CANONICAL_RE.test(normalizeIcd10Code(raw));
}

/** Validate a WHO ICD-11 MMS stem code (excludes `I`/`O`, requires digit in position 3). */
export function isValidIcd11StemSyntax(raw: string): boolean {
  return ICD11_STEM_RE.test(raw.trim().toUpperCase());
}

/** Validate a WHO ICD-11 MMS Chapter X extension code (`XA7RE3`, `XN6P4`, `XK9K`). */
export function isValidIcd11ExtensionSyntax(raw: string): boolean {
  return ICD11_EXT_RE.test(raw.trim().toUpperCase());
}

/**
 * Validate a WHO ICD-11 MMS stem code or postcoordinated cluster
 * (`StemExpr ("/" StemExpr)*`, `StemExpr := Stem ("&" Extension)*`).
 * Rejects empty components, misplaced extension codes, stems after `&`,
 * forbidden `I`/`O`, and letters in stem position 3.
 */
export function isValidIcd11ClusterSyntax(raw: string): boolean {
  const s = raw.trim().toUpperCase();
  if (!s || /\s/u.test(s)) return false;
  for (const branch of s.split('/')) {
    if (!branch) return false;
    const parts = branch.split('&');
    if (!isValidIcd11StemSyntax(parts[0] ?? '')) return false;
    for (let i = 1; i < parts.length; i++) {
      if (!isValidIcd11ExtensionSyntax(parts[i] ?? '')) return false;
    }
  }
  return true;
}

/** Validate code syntax for the given ICD code system. */
export function isValidIcdSyntax(kind: IcdCodeKind, raw: string): boolean {
  switch (kind) {
    case 'icd9':
      return isValidIcd9Syntax(raw);
    case 'icd10':
      return isValidIcd10Syntax(raw);
    case 'icd11':
      return isValidIcd11ClusterSyntax(raw);
  }
}

function versionDigitsToKind(digits: string): IcdCodeKind | null {
  if (digits === '9') return 'icd9';
  if (digits === '10') return 'icd10';
  if (digits === '11') return 'icd11';
  return null;
}

// Candidate inline ICD matcher across ICD-9, ICD-10-CM, and WHO ICD-11 MMS
// (stems and `&`/`/` postcoordinated clusters). Every candidate token is
// verified against `isValidIcdSyntax(kind, token)` so stray prose and
// malformed clusters never extract or get stripped.
const ICD_CANDIDATE_RE =
  /([ \t]*[([]?[ \t]*)(ICD[-\s]?(9|10|11)(?:\s+Codes?)?[\s:—–-]+)([^\s()[\],;:—–-]+)([ \t]*[)\]]?)/giu;

// Whole-line ICD matcher for `preprocessSoap` (catches leading bullets/numbers
// and trailing " — <description>" suffixes without leaving orphaned text).
const ICD_LINE_CANDIDATE_RE =
  /^[ \t]*(?:(?:[-*•]|\d+\.)[ \t]+)?ICD[-\s]?(9|10|11)(?:\s+Codes?)?[\s:—–-]+([^\s()[\],;:—–-]+).*$/gimu;

/** Extract all syntactically valid ICD-9/10/11 codes from text, returning cleaned-up strings. */
export function extractIcdCodes(text: string): string[] {
  const results: string[] = [];
  for (const m of text.matchAll(ICD_CANDIDATE_RE)) {
    const prefix = m[2];
    const kind = versionDigitsToKind(m[3]);
    const rawToken = m[4];
    if (!prefix || !kind || !rawToken) continue;
    const cleanToken = rawToken.replace(/\.+$/u, '');
    if (!cleanToken || !isValidIcdSyntax(kind, cleanToken)) continue;
    results.push(`${prefix}${cleanToken}`);
  }
  return results;
}
const NOT_DISCUSSED_LINE_RE = /^.*?:\s*Not discussed.*$/gimu;
const LEADING_BULLET_RE = /^[-•*]\s+/gmu;

/**
 * Clean SOAP text for speed-reading:
 *   - Strip ICD-9 / ICD-10 / ICD-11 code fragments (they slow reading without adding meaning)
 *   - Strip "<Field>: Not discussed" filler lines
 *   - Strip leading `-`, `•`, `*` bullets
 */
export function preprocessSoap(text: string): string {
  return text
    // Strip whole ICD code lines first (catches the " — <description>"
    // suffix that inline stripping alone would leave orphaned).
    .replace(ICD_LINE_CANDIDATE_RE, (full, ver: string, rawToken: string) => {
      const kind = versionDigitsToKind(ver);
      const cleanToken = rawToken.replace(/\.+$/u, '');
      return kind && cleanToken && isValidIcdSyntax(kind, cleanToken) ? '' : full;
    })
    // Then strip any remaining inline ICD fragments (e.g. "(ICD-9: 401.9)"
    // or "[ICD-11: BA41.0&XA7RE3]" mid-sentence) that weren't on their own line.
    .replace(
      ICD_CANDIDATE_RE,
      (full, lead: string, _prefix: string, ver: string, rawToken: string, trail: string) => {
        const kind = versionDigitsToKind(ver);
        const cleanToken = rawToken.replace(/\.+$/u, '');
        if (!kind || !cleanToken || !isValidIcdSyntax(kind, cleanToken)) return full;
        const hadSentenceDot = rawToken.endsWith('.');
        const enclosed =
          (lead.includes('(') && trail.includes(')')) ||
          (lead.includes('[') && trail.includes(']'));
        if (enclosed) return '';
        return hadSentenceDot ? '.' : '';
      },
    )
    .replace(NOT_DISCUSSED_LINE_RE, '')
    .replace(LEADING_BULLET_RE, '')
    .replace(/\n{3,}/gu, '\n\n')
    .trim();
}

export interface Section {
  /** Display name in title case, e.g. "Subjective". */
  name: string;
  /** Index of the header token in the tokenize() output. */
  startWordIndex: number;
  /** Exclusive end index (== next section's start, or tokens.length). */
  endWordIndex: number;
  /** Words in the body (excluding the header token). */
  wordCount: number;
}

const DISPLAY_NAMES: Record<string, string> = {
  'subjective': 'Subjective',
  'objective': 'Objective',
  'assessment': 'Assessment',
  'plan': 'Plan',
  'differential diagnosis': 'Differential Diagnosis',
  'follow up': 'Follow Up',
  'follow-up': 'Follow Up',
  'clinical synopsis': 'Clinical Synopsis',
};

/**
 * Scan tokenized text for SOAP section headers. Returns sections in source
 * order. Index bounds cover the header token + body words, exclusive end.
 */
export function detectSections(text: string): Section[] {
  const tokens = tokenize(text);
  const hits: Array<{ name: string; startWordIndex: number }> = [];

  for (let i = 0; i < tokens.length; i++) {
    const t = tokens[i];
    if (t.kind !== 'header') continue;
    const stripped = t.word
      .replace(LEADING_EMPHASIS, '')
      .replace(TRAILING_EMPHASIS, '');
    const key = stripped.slice(0, -1).toLowerCase().trim();
    const display = DISPLAY_NAMES[key];
    if (display) hits.push({ name: display, startWordIndex: i });
  }

  return hits.map((hit, idx) => {
    const end = idx + 1 < hits.length ? hits[idx + 1].startWordIndex : tokens.length;
    return {
      name: hit.name,
      startWordIndex: hit.startWordIndex,
      endWordIndex: end,
      wordCount: end - hit.startWordIndex - 1, // exclude the header token
    };
  });
}
