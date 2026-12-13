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

// Matches: "(ICD-10: X00.0)", "[ICD-9: 250.00]", " ICD-10: J45.909",
// "ICD-9 Code: V70.0", "ICD-10 Code: Z00.00" (SOAP template output format),
// and BC MSP-additional alpha-suffix codes like "ICD-9: 01A" (the trailing
// [A-Z]? captures the suffix that distinguishes 01A from bare 01).
// Tolerates ICD9 (no hyphen), ICD 9 (space), plural Codes, ICD-9 - 847.2 /
// ICD-9 — 847.2 (dash/em-dash separator instead of colon), and no-space forms
// like ICD-9:401.9.
const ICD_RE =
  /\s*[([]?\s*ICD[-\s]?\d+(?:\s+Codes?)?[\s:—–-]+[A-Z]?\d+(?:\.\d+)?[A-Z]?\s*[)\]]?/giu;

// Strips a full ICD code LINE including any leading bullet/list marker
// (`- `, `* `, `• `, `1. `) and trailing description (` — <desc>`,
// `: <desc>`, ` (<desc>)`). Used by preprocessSoap so the speed-reader
// doesn't show orphaned description fragments glued together when multiple
// per-code lines are emitted. ICD_RE alone only consumes the code prefix/body.
const ICD_LINE_RE =
  /^[ \t]*(?:(?:[-*•]|\d+\.)[ \t]+)?ICD[-\s]?\d+(?:\s+Codes?)?[\s:—–-]+[A-Z]?\d+(?:\.\d+)?[A-Z]?.*$/gimu;

/** Extract all ICD codes from text, returning cleaned-up code strings. */
export function extractIcdCodes(text: string): string[] {
  return text.match(ICD_RE)?.map(s => s.replace(/^([([\s]+)|([)\]\s]+)$/g, '')) ?? [];
}
const NOT_DISCUSSED_LINE_RE = /^.*?:\s*Not discussed.*$/gimu;
const LEADING_BULLET_RE = /^[-•*]\s+/gmu;

/**
 * Clean SOAP text for speed-reading:
 *   - Strip ICD-9 / ICD-10 code fragments (they slow reading without adding meaning)
 *   - Strip "<Field>: Not discussed" filler lines
 *   - Strip leading `-`, `•`, `*` bullets
 */
export function preprocessSoap(text: string): string {
  return text
    // Strip whole ICD code lines first (catches the " — <description>"
    // suffix that ICD_RE alone would leave orphaned).
    .replace(ICD_LINE_RE, '')
    // Then strip any remaining inline ICD fragments (e.g. "(ICD-9: 401.9)"
    // mid-sentence) that weren't on their own line.
    .replace(ICD_RE, '')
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
