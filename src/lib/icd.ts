/**
 * ICD code validation across ICD-9 (BC MSP), ICD-10-CM, and WHO ICD-11 MMS.
 *
 * New-format recordings carry structured `metadata.icd_codes` entries (with
 * explicit `kind: 'icd9' | 'icd10' | 'icd11'`); legacy recordings fall back
 * to mining inline `ICD-9:` / `ICD-10:` / `ICD-11:` lines from note text.
 *
 * `resolveIcdCodes` remains synchronous: it reads ICD-9 codes from the cached
 * MSP set (or Rust validation cache) and ICD-10 / ICD-11 codes from the
 * reactive Rust `validate_icd_codes` cache (`Icd9Store.validationCache`), so
 * 74,719 ICD-10-CM and 35,339 ICD-11 MMS entries never ship over IPC to JS.
 * Persisted `metadata.icd_codes` entries always validate against their own
 * stored `entry.kind`, never reinterpreted after a settings change.
 */
import {
  extractIcdCodes,
  isValidIcd9Syntax,
  isValidIcd10Syntax,
  isValidIcd11ClusterSyntax,
  isValidIcd11ExtensionSyntax,
  isValidIcd11StemSyntax,
  isValidIcdSyntax,
  normalizeIcd10Code,
  type IcdCodeKind,
} from './rsvp/engine';

export {
  isValidIcd9Syntax,
  isValidIcd10Syntax,
  isValidIcd11ClusterSyntax,
  isValidIcd11ExtensionSyntax,
  isValidIcd11StemSyntax,
  isValidIcdSyntax,
  normalizeIcd10Code,
  type IcdCodeKind,
};

/** Wire result from Rust `validate_icd_codes`. */
export interface IcdValidationResult {
  code: string;
  normalized_code: string;
  kind: IcdCodeKind;
  valid: boolean;
  official_description: string | null;
  display_description: string | null;
  uri?: string | null;
}

/** One item passed to Rust `validate_icd_codes`. */
export interface IcdValidationRequestItem {
  code: string;
  kind: IcdCodeKind;
}

export interface ValidatedIcdCode {
  /** Original extracted string, e.g. "ICD-9 Code: 401.9", "ICD-11 Code: BA41.0". */
  raw: string;
  /** Prefix-stripped code, e.g. "401.9", "U07.1", "BA41.0&XA7RE3" — what the chip displays. */
  bare: string;
  /** Authoritative code system for this entry (persisted `entry.kind` or parsed prefix). */
  kind?: IcdCodeKind;
  /** True if the code is on its authoritative catalog, false if not, null if
   *  validation is pending or unavailable. */
  valid: boolean | null;
  /** Explaining title for the code: the note's own description text first,
   *  otherwise the Rust-validated display/official description (or MSP
   *  description fallback for ICD-9), or null when neither is available. */
  description: string | null;
  /** Official WHO URI for validated ICD-11 entries (preserved per WHO §1.2.2(c)). */
  uri?: string | null;
}

/**
 * Per-line `ICD-9 Code: 847.2 — Sprain of lumbar` / `ICD-10 Code: U07.1 — COVID-19` /
 * `ICD-11 Code: BA41.0&XA7RE3 — Anterior STEMI` form, plus common LLM variants:
 * leading bullet/list markers (`- `, `* `, `• `, `1. `), plural `Codes`,
 * colon-separated descriptions, and parenthesized descriptions.
 */
const ICD_DESC_LINE_RE =
  /^[ \t]*(?:(?:[-*•]|\d+\.)[ \t]+)?ICD[-\s]?(9|10|11)(?:\s+Codes?)?[\s:—–-]+([^\s()[\],;:—–-]+)[ \t]*(?:[—–:-][ \t]*(.+?)|\(\s*(.+?)\s*\))[ \t\r]*$/gimu;

function versionDigitsToKind(digits: string | undefined): IcdCodeKind {
  if (digits === '10') return 'icd10';
  if (digits === '11') return 'icd11';
  return 'icd9';
}

function kindToVersionDigits(kind: IcdCodeKind): string {
  switch (kind) {
    case 'icd10':
      return '10';
    case 'icd11':
      return '11';
    default:
      return '9';
  }
}

/**
 * Canonical normalized code key for a given ICD system:
 * - ICD-9: zero-padded 3-digit integer for pure-numeric codes (`1.0` -> `001.0`), else trimmed uppercase.
 * - ICD-10: canonical dotted uppercase (`s060x1a` -> `S06.0X1A`, `u07.1` -> `U07.1`).
 * - ICD-11: trimmed uppercase (`ba41.0&xa7re3` -> `BA41.0&XA7RE3`).
 */
export function normalizeIcdCodeForKind(kind: IcdCodeKind, raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed) return '';
  if (kind === 'icd10') return normalizeIcd10Code(trimmed);
  if (kind === 'icd11') return trimmed.toUpperCase();
  const forms = normalizedForms(trimmed);
  // Last form is the zero-padded uppercase form when applicable, else uppercase.
  return forms[forms.length - 1] ?? trimmed.toUpperCase();
}

/** Cache key in `Icd9Store.validationCache` (and dedup key across systems). */
export function icdValidationCacheKey(kind: IcdCodeKind, rawCode: string): string {
  return `${kind}:${normalizeIcdCodeForKind(kind, rawCode)}`;
}

/**
 * Collect the per-code descriptions embedded in note text. Keys are
 * uppercase-normalized bare codes (and canonical normalized forms for ICD-10).
 * First occurrence wins. When `kindFilter` is supplied, descriptions from
 * other code systems are excluded even if their bare codes coincide.
 */
export function extractIcdDescriptions(text: string, kindFilter?: IcdCodeKind): Map<string, string> {
  const map = new Map<string, string>();
  for (const m of text.matchAll(ICD_DESC_LINE_RE)) {
    const kind = versionDigitsToKind(m[1]);
    if (kindFilter !== undefined && kind !== kindFilter) continue;
    const rawCode = m[2]?.replace(/\.+$/u, '');
    const desc = (m[3] ?? m[4])?.trim();
    if (!rawCode || !desc || !isValidIcdSyntax(kind, rawCode)) continue;
    const upper = rawCode.toUpperCase();
    const canonical = normalizeIcdCodeForKind(kind, rawCode);
    if (!map.has(upper)) map.set(upper, desc);
    if (canonical && !map.has(canonical)) map.set(canonical, desc);
  }
  return map;
}

/**
 * Soften the MSP source's ALL-CAPS descriptions ("LUMBAR",
 * "ESSENTIAL HYPERTENSION: NOT SPECIFIED AS MALIGNANT OR BENIGN") into
 * title case for the billing-code list, keeping possessives like
 * "Whipple's" readable. Note-written descriptions and official ICD-10/ICD-11
 * titles are already proper-cased and pass through untouched.
 */
function toDisplayCase(desc: string): string {
  return desc
    .toLowerCase()
    .replace(/\b[a-z]/g, (c, offset: number, str: string) =>
      offset >= 2 && str[offset - 1] === "'" && /[a-z]/.test(str[offset - 2])
        ? c
        : c.toUpperCase(),
    );
}

/**
 * Resolve the explaining title for a bare code: the note's own
 * description first, then a cached Rust validation description, then the
 * official MSP description (ICD-9 only).
 */
function resolveDescription(
  bare: string,
  kind: IcdCodeKind,
  noteDescs: ReadonlyMap<string, string>,
  mspDescriptions: ReadonlyMap<string, string> | null,
  cached?: IcdValidationResult,
): string | null {
  const candidates =
    kind === 'icd9'
      ? normalizedForms(bare)
      : [bare.trim().toUpperCase(), normalizeIcdCodeForKind(kind, bare)];
  for (const form of candidates) {
    const note = noteDescs.get(form);
    if (note) return note;
  }
  if (cached) {
    const fromCache = cached.display_description ?? cached.official_description;
    if (fromCache) {
      return kind === 'icd9' ? toDisplayCase(fromCache) : fromCache;
    }
  }
  if (kind === 'icd9' && mspDescriptions) {
    for (const form of normalizedForms(bare)) {
      const msp = mspDescriptions.get(form);
      if (msp) return toDisplayCase(msp);
    }
  }
  return null;
}

/**
 * Strip the `ICD-N` / `ICD-N Code:` prefix (including `ICD9`, `ICD 9`,
 * `ICD-10`, `ICD-11`, plural `Codes`, and `:`, `-`, `–`, `—` separators) and
 * surrounding brackets, returning the bare code (e.g. "401.9", "U07.1",
 * "BA41.0&XA7RE3").
 */
export function stripIcdPrefix(raw: string): string {
  return raw
    .replace(/^\(?\[?\s*ICD[-\s]?\d+(?:\s*Codes?\b)?[\s:—–-]*/iu, '')
    .replace(/^[()[\s]+|[)\]\s]+$/gu, '')
    .trim();
}

/**
 * Normalize a bare ICD-9 code for membership comparison.
 *
 * The MSP list uses uppercase alpha codes (`V70.0`, `01A`, `E01`) and
 * zero-padded numeric codes (`001.0`, `042`), while a model may emit
 * lowercase (`v70.0`, `01a`, `e01`) or trimmed numeric forms (`1.0`,
 * `42`). Returns the deduplicated candidate forms to try (original,
 * uppercase when different, and zero-padded numeric when different).
 */
export function normalizedForms(code: string): string[] {
  const trimmed = code.trim();
  const forms = [trimmed];
  const upper = trimmed.toUpperCase();
  if (upper !== trimmed) forms.push(upper);
  // Pure-numeric codes: zero-pad the integer part to 3 digits.
  const dotIdx = upper.indexOf('.');
  let padded: string | undefined;
  if (dotIdx > 0) {
    const intPart = upper.slice(0, dotIdx);
    const rest = upper.slice(dotIdx);
    if (/^\d+$/.test(intPart)) {
      padded = String(Number(intPart)).padStart(3, '0') + rest;
    }
  } else if (/^\d+$/.test(upper)) {
    padded = String(Number(upper)).padStart(3, '0');
  }
  // Only include the padded form when it differs — avoids duplicates like
  // ["780","780"] for already-3-digit numeric codes.
  if (padded !== undefined && !forms.includes(padded)) forms.push(padded);
  return forms;
}

/**
 * Validate a raw extracted ICD-9 code against the MSP set.
 *
 * @returns `true` if the bare code is on the list, `false` if it is
 *   not, or `null` if the set isn't loaded yet (can't validate), or if
 *   the stripped bare code contains no digit (stray prose noise).
 */
export function validateIcdCode(
  raw: string,
  codeSet: Set<string> | null,
): boolean | null {
  if (!codeSet) return null;
  const bare = stripIcdPrefix(raw);
  if (!bare) return null;
  // Stray prose guard: a valid ICD code always contains at least one
  // digit. Matches like "ICD-9." (no code body) are extraction noise.
  if (!/\d/.test(bare)) return null;
  return normalizedForms(bare).some((f) => codeSet.has(f));
}

/** ICD coding mode — mirrors the Rust IcdVersion enum (snake_case). */
export type IcdMode = 'icd9' | 'icd10' | 'icd11' | 'both';

/**
 * Extract and validate ICD codes from legacy inline note text.
 *
 * Each extracted code validates against its own code system (derived from its
 * `ICD-9` / `ICD-10` / `ICD-11` prefix):
 * - `icd9`: uses `validationCache` when present, else the cached BC MSP `codeSet`
 * - `icd10` / `icd11`: uses `validationCache` populated asynchronously via Rust
 *   `validate_icd_codes` (renders neutral `valid: null` until resolved)
 */
export function extractIcdCodesValidated(
  text: string,
  codeSet: Set<string> | null,
  _mode: IcdMode = 'icd9',
  mspDescriptions: ReadonlyMap<string, string> | null = null,
  validationCache: ReadonlyMap<string, IcdValidationResult> | null = null,
): ValidatedIcdCode[] {
  const descriptionsByKind = new Map<IcdCodeKind, Map<string, string>>();
  const byKey = new Map<string, ValidatedIcdCode>();
  for (const raw of extractIcdCodes(text)) {
    const bare = stripIcdPrefix(raw);
    const version = raw.match(/ICD[-\s]?(9|10|11)/i)?.[1] ?? '9';
    const kind = versionDigitsToKind(version);
    let noteDescs = descriptionsByKind.get(kind);
    if (!noteDescs) {
      noteDescs = extractIcdDescriptions(text, kind);
      descriptionsByKind.set(kind, noteDescs);
    }
    const cacheKey = icdValidationCacheKey(kind, bare);
    const cached = validationCache?.get(cacheKey);
    const valid =
      cached !== undefined
        ? cached.valid
        : kind === 'icd9'
          ? validateIcdCode(raw, codeSet)
          : null;
    const displayBare = kind === 'icd10' ? normalizeIcd10Code(bare) : bare;
    const row: ValidatedIcdCode = {
      raw,
      bare: displayBare,
      kind,
      valid,
      description: resolveDescription(displayBare, kind, noteDescs, mspDescriptions, cached),
      uri: cached?.uri ?? null,
    };
    const existing = byKey.get(cacheKey);
    if (!existing) {
      byKey.set(cacheKey, row);
    } else if (!existing.description && row.description) {
      existing.description = row.description;
    }
  }
  return [...byKey.values()];
}

/** Heading for the displayed codes, falling back to settings for an empty list. */
export function billingCodesLabel(
  mode: IcdMode = 'icd9',
  codes: readonly ValidatedIcdCode[] = [],
): string {
  if (codes.length > 0) {
    const present = new Set(codes.map((code) => code.kind ?? 'icd9'));
    const kinds: IcdCodeKind[] = ['icd9', 'icd10', 'icd11'];
    const labels = kinds.filter((kind) => present.has(kind)).map((kind) => `ICD-${kind.slice(3)}`);
    return `Billing codes (${labels.join('/')})`;
  }
  switch (mode) {
    case 'icd10':
      return 'Billing codes (ICD-10)';
    case 'icd11':
      return 'Billing codes (ICD-11)';
    case 'both':
      return 'Billing codes (ICD-9/ICD-10)';
    default:
      return 'Billing codes (ICD-9)';
  }
}

// ─── metadata.icd_codes (structured codes, note body is code-free) ──────────

/**
 * One entry of `recordings.metadata.icd_codes` — written by the backend
 * at generation time when it strips the per-code ICD lines out of the
 * SOAP note. Mirrors the Rust `ExtractedIcdCode` wire shape
 * (`soap_generator::postprocess`); keep the two in sync.
 */
export interface IcdCodeMetadataEntry {
  code: string;
  description?: string | null;
  kind?: IcdCodeKind;
}

/**
 * Type guard for `metadata.icd_codes`. Returns `null` when the key is
 * absent (or not an array) — a legacy recording whose codes live inline
 * in the note text (mined via `extractIcdCodesValidated` as fallback).
 *
 * Individual entries are validated and malformed ones are DROPPED, not
 * fatal. `kind` is constrained to the wire vocabulary (`'icd9' | 'icd10' | 'icd11'`).
 */
export function icdCodeMetadataEntries(metadata: unknown): IcdCodeMetadataEntry[] | null {
  if (typeof metadata !== 'object' || metadata === null) return null;
  const raw = (metadata as Record<string, unknown>)['icd_codes'];
  if (!Array.isArray(raw)) return null;
  return raw.flatMap((e): IcdCodeMetadataEntry[] => {
    if (typeof e !== 'object' || e === null) return [];
    const rec = e as Record<string, unknown>;
    const code = rec['code'];
    if (typeof code !== 'string' || code.length === 0) return [];
    const description = rec['description'];
    if (description !== undefined && description !== null && typeof description !== 'string') {
      return [];
    }
    const kind = rec['kind'];
    if (kind !== undefined && kind !== 'icd9' && kind !== 'icd10' && kind !== 'icd11') return [];
    return [{ code, description: description as string | null | undefined, kind }];
  });
}

/**
 * Map structured metadata codes to the list's `ValidatedIcdCode` rows.
 *
 * Persisted entries ALWAYS validate against their own stored `entry.kind`
 * (defaulting to `'icd9'` for legacy entries without `kind`), never
 * reinterpreted when the user changes their Settings ICD coding standard.
 */
export function icdCodesFromMetadata(
  entries: IcdCodeMetadataEntry[],
  codeSet: Set<string> | null,
  _mode: IcdMode = 'icd9',
  mspDescriptions: ReadonlyMap<string, string> | null = null,
  validationCache: ReadonlyMap<string, IcdValidationResult> | null = null,
): ValidatedIcdCode[] {
  const byCode = new Map<string, ValidatedIcdCode>();
  for (const entry of entries) {
    const kind: IcdCodeKind = entry.kind ?? 'icd9';
    const bare = kind === 'icd10' ? normalizeIcd10Code(entry.code) : entry.code;
    const cacheKey = icdValidationCacheKey(kind, bare);
    const cached = validationCache?.get(cacheKey);
    const valid =
      cached !== undefined
        ? cached.valid
        : kind === 'icd9'
          ? validateIcdCode(bare, codeSet)
          : null;
    const description =
      entry.description?.trim() ||
      resolveDescription(bare, kind, new Map(), mspDescriptions, cached);
    const row: ValidatedIcdCode = {
      raw: `ICD-${kindToVersionDigits(kind)} Code: ${bare}`,
      bare,
      kind,
      valid,
      description,
      uri: cached?.uri ?? null,
    };
    const existing = byCode.get(cacheKey);
    if (!existing) {
      byCode.set(cacheKey, row);
    } else if (!existing.description && row.description) {
      existing.description = row.description;
    }
  }
  return [...byCode.values()];
}

/**
 * Resolve the billing codes for a recording synchronously: from
 * `metadata.icd_codes` when present (new-format recordings — the note body is
 * code-free), otherwise by mining the note text (legacy recordings).
 */
export function resolveIcdCodes(
  metadata: unknown,
  noteText: string | null,
  codeSet: Set<string> | null,
  mode: IcdMode = 'icd9',
  mspDescriptions: ReadonlyMap<string, string> | null = null,
  validationCache: ReadonlyMap<string, IcdValidationResult> | null = null,
): ValidatedIcdCode[] {
  const entries = icdCodeMetadataEntries(metadata);
  if (entries) {
    return icdCodesFromMetadata(entries, codeSet, mode, mspDescriptions, validationCache);
  }
  return noteText
    ? extractIcdCodesValidated(noteText, codeSet, mode, mspDescriptions, validationCache)
    : [];
}

/** Build the batch validation request items for a resolved billing-code list. */
export function collectValidationRequests(codes: ValidatedIcdCode[]): IcdValidationRequestItem[] {
  return codes.map((c) => ({ code: c.bare, kind: c.kind ?? 'icd9' }));
}
