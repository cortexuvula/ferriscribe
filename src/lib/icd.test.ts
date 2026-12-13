import { describe, it, expect } from 'vitest';
import {
  stripIcdPrefix,
  normalizedForms,
  normalizeIcd10Code,
  isValidIcd9Syntax,
  isValidIcd10Syntax,
  isValidIcd11StemSyntax,
  isValidIcd11ExtensionSyntax,
  isValidIcd11ClusterSyntax,
  icdValidationCacheKey,
  validateIcdCode,
  extractIcdCodesValidated,
  extractIcdDescriptions,
  billingCodesLabel,
  icdCodeMetadataEntries,
  icdCodesFromMetadata,
  resolveIcdCodes,
  type IcdValidationResult,
} from './icd';

describe('stripIcdPrefix', () => {
  it('strips "ICD-9 Code:" prefix', () => {
    expect(stripIcdPrefix('ICD-9 Code: 401.9')).toBe('401.9');
  });

  it('strips "ICD-9:" prefix', () => {
    expect(stripIcdPrefix('ICD-9: 847.2')).toBe('847.2');
  });

  it('strips "ICD-10 Code:" prefix', () => {
    expect(stripIcdPrefix('ICD-10 Code: Z00.00')).toBe('Z00.00');
  });

  it('strips surrounding brackets', () => {
    expect(stripIcdPrefix('[ICD-9: 250.0]')).toBe('250.0');
  });

  it('strips parentheses', () => {
    expect(stripIcdPrefix('(ICD-9: V70.0)')).toBe('V70.0');
  });

  it('handles lowercase', () => {
    expect(stripIcdPrefix('icd-9: 401.9')).toBe('401.9');
  });

  it('strips hyphenless, space-separated, and plural-Codes prefixes', () => {
    expect(stripIcdPrefix('ICD9: 401.9')).toBe('401.9');
    expect(stripIcdPrefix('ICD 9: 401.9')).toBe('401.9');
    expect(stripIcdPrefix('ICD9 847.2')).toBe('847.2');
    expect(stripIcdPrefix('ICD-9:401.9')).toBe('401.9');
    expect(stripIcdPrefix('ICD-9 Codes: 401.9')).toBe('401.9');
  });

  it('strips hyphen, en-dash, and em-dash separators cleanly', () => {
    expect(stripIcdPrefix('ICD-9 - 847.2')).toBe('847.2');
    expect(stripIcdPrefix('ICD-9 – 847.2')).toBe('847.2');
    expect(stripIcdPrefix('ICD-9 — 847.2')).toBe('847.2');
    expect(stripIcdPrefix('ICD-9 Code — 847.2')).toBe('847.2');
  });
});

describe('normalizedForms', () => {
  it('zero-pads numeric codes with decimal', () => {
    const forms = normalizedForms('1.0');
    expect(forms).toContain('001.0');
    expect(forms).toContain('1.0');
  });

  it('zero-pads integer codes', () => {
    const forms = normalizedForms('42');
    expect(forms).toContain('042');
    expect(forms).toContain('42');
  });

  it('preserves already-padded codes', () => {
    const forms = normalizedForms('001.0');
    expect(forms).toContain('001.0');
  });

  it('does not alter alpha-suffix MSP codes', () => {
    const forms = normalizedForms('01A');
    expect(forms).toEqual(['01A']);
  });

  it('does not alter V-codes', () => {
    const forms = normalizedForms('V70.0');
    expect(forms).toEqual(['V70.0']);
  });

  it('includes uppercase form for lowercase alpha codes', () => {
    expect(normalizedForms('v70.0')).toEqual(['v70.0', 'V70.0']);
    expect(normalizedForms('01a')).toEqual(['01a', '01A']);
    expect(normalizedForms('e01')).toEqual(['e01', 'E01']);
  });

  it('does not zero-pad empty string into 000', () => {
    expect(normalizedForms('')).toEqual(['']);
  });
});

describe('validateIcdCode', () => {
  const mspSet = new Set(['401.9', '847.2', '250.0', 'V70.0', '01A', 'E01', '001.0']);

  it('returns true for a code on the list', () => {
    expect(validateIcdCode('ICD-9: 401.9', mspSet)).toBe(true);
  });

  it('returns false for a code not on the list', () => {
    expect(validateIcdCode('ICD-9: 999.99', mspSet)).toBe(false);
  });

  it('returns null when the set is not loaded', () => {
    expect(validateIcdCode('ICD-9: 401.9', null)).toBeNull();
  });

  it('accepts zero-padded form via normalization', () => {
    // Model emits "1.0", list has "001.0".
    expect(validateIcdCode('ICD-9: 1.0', mspSet)).toBe(true);
  });

  it('validates V-codes', () => {
    expect(validateIcdCode('ICD-9: V70.0', mspSet)).toBe(true);
  });

  it('validates alpha-suffix MSP codes', () => {
    expect(validateIcdCode('ICD-9: 01A', mspSet)).toBe(true);
  });

  it('validates lowercase alpha codes against uppercase MSP set', () => {
    expect(validateIcdCode('ICD-9: v70.0', mspSet)).toBe(true);
    expect(validateIcdCode('ICD-9: 01a', mspSet)).toBe(true);
    expect(validateIcdCode('ICD-9: e01', mspSet)).toBe(true);
  });

  it('validates hyphenless, space-separated, and dash-separated prefixes', () => {
    expect(validateIcdCode('ICD9: 401.9', mspSet)).toBe(true);
    expect(validateIcdCode('ICD 9: 401.9', mspSet)).toBe(true);
    expect(validateIcdCode('ICD-9 — 847.2', mspSet)).toBe(true);
    expect(validateIcdCode('ICD-9 – 847.2', mspSet)).toBe(true);
    expect(validateIcdCode('ICD-9 - 847.2', mspSet)).toBe(true);
  });

  it('returns null for stray prose with no digit (extraction noise)', () => {
    // BUG-4 regression: "ICD-9." prose matches the loose regex but has
    // no code body — must render neutral, not as a false billing warning.
    expect(validateIcdCode('ICD-9.', mspSet)).toBeNull();
    expect(validateIcdCode('ICD-9 codes.', mspSet)).toBeNull();
  });
});

describe('extractIcdCodesValidated', () => {
  const mspSet = new Set(['401.9', '847.2']);

  it('extracts and validates codes', () => {
    const text = 'ICD-9 Code: 847.2\nICD-9 Code: 999.99';
    const result = extractIcdCodesValidated(text, mspSet);
    expect(result).toHaveLength(2);
    expect(result[0].raw).toMatch(/847.2/);
    expect(result[0].valid).toBe(true);
    expect(result[1].raw).toMatch(/999.99/);
    expect(result[1].valid).toBe(false);
  });

  it('returns valid=null when set is null', () => {
    const text = 'ICD-9 Code: 847.2';
    const result = extractIcdCodesValidated(text, null);
    expect(result).toHaveLength(1);
    expect(result[0].valid).toBeNull();
  });

  it('does not validate ICD-10 codes (both mode)', () => {
    const text = 'ICD-10 Code: Z00.00';
    const result = extractIcdCodesValidated(text, mspSet);
    expect(result).toHaveLength(1);
    expect(result[0].valid).toBeNull();
  });

  it('keeps ICD-9 prefix codes validated against MSP even after switching Settings mode', () => {
    // Explicit ICD-9 inline codes always validate against ICD-9 (never reinterpreted
    // as ICD-10/ICD-11 when Settings switches to another coding system).
    const text = 'ICD-9 Code: 401.9';
    const result = extractIcdCodesValidated(text, mspSet, 'icd10');
    expect(result).toHaveLength(1);
    expect(result[0].kind).toBe('icd9');
    expect(result[0].valid).toBe(true);
  });

  it('validates ICD-9 codes in both mode', () => {
    const text = 'ICD-9 Code: 847.2';
    const result = extractIcdCodesValidated(text, mspSet, 'both');
    expect(result[0].valid).toBe(true);
  });

  it('defaults to icd9 mode when no mode given', () => {
    const text = 'ICD-9 Code: 847.2';
    const result = extractIcdCodesValidated(text, mspSet);
    expect(result[0].valid).toBe(true);
  });

  // ---- Edge cases (F-coverage gap fill) ----

  it('stripIcdPrefix handles empty and whitespace-only', () => {
    expect(stripIcdPrefix('')).toBe('');
    expect(stripIcdPrefix('   ')).toBe('');
  });

  it('stripIcdPrefix leaves a bare code (no prefix) intact', () => {
    // No "ICD-N" prefix → the regex doesn't match → bare code returned.
    expect(stripIcdPrefix('401.9')).toBe('401.9');
    expect(stripIcdPrefix('V70.0')).toBe('V70.0');
  });

  it('normalizedForms does not produce duplicate for already-3-digit code', () => {
    // F3 dedup guard: "780" is already 3 digits → no duplicate form.
    expect(normalizedForms('780')).toEqual(['780']);
  });

  it('normalizedForms handles trailing-zero difference as distinct (documents behavior)', () => {
    // The MSP list uses specific trailing-zero forms (e.g. 250.00 exists,
    // 250.0 exists as a parent). normalizedForms does NOT reconcile
    // trailing zeros — 250.00 and 250.0 are treated as distinct. This
    // test documents that behavior so a future change is intentional.
    const forms00 = normalizedForms('250.00');
    const forms0 = normalizedForms('250.0');
    expect(forms00).not.toEqual(forms0);
  });

  it('validateIcdCode returns null for whitespace-only raw', () => {
    expect(validateIcdCode('   ', mspSet)).toBeNull();
  });

  it('validateIcdCode returns null for alpha-only body with no digit', () => {
    // Stray-prose guard: "ICD-9: ABC" has no digit in the code body.
    expect(validateIcdCode('ICD-9: ABC', mspSet)).toBeNull();
  });

  it('extractIcdCodesValidated returns [] for empty text', () => {
    expect(extractIcdCodesValidated('', mspSet)).toEqual([]);
    expect(extractIcdCodesValidated('no codes here', mspSet)).toEqual([]);
  });

  it('mixed ICD-9 and ICD-10 in both mode: only ICD-9 validates', () => {
    // In both mode, ICD-9 codes validate against the MSP set; ICD-10
    // codes render neutral. Both appear in the result array.
    const text = 'ICD-9 Code: 847.2\nICD-10 Code: Z00.00';
    const result = extractIcdCodesValidated(text, mspSet, 'both');
    expect(result).toHaveLength(2);
    const icd9 = result.find((r) => /ICD-9/.test(r.raw));
    const icd10 = result.find((r) => /ICD-10/.test(r.raw));
    expect(icd9?.valid).toBe(true);
    expect(icd10?.valid).toBeNull();
  });

  it('validates each inline code against its own standard (ICD-9 via MSP, ICD-10 neutral until cached)', () => {
    const text = 'ICD-9 Code: 401.9\nICD-10 Code: I10';
    const result = extractIcdCodesValidated(text, mspSet, 'icd10');
    const icd9Row = result.find((r) => r.kind === 'icd9');
    const icd10Row = result.find((r) => r.kind === 'icd10');
    expect(icd9Row?.valid).toBe(true);
    expect(icd10Row?.valid).toBeNull();
  });

  it('validates ICD9, ICD 9, and em-dash separated ICD-9 variants instead of skipping or failing', () => {
    const text = [
      'ICD9: 401.9',
      'ICD 9: 847.2',
      'ICD-9 — 847.2',
      'ICD10: Z00.00',
    ].join('\n');
    const result = extractIcdCodesValidated(text, mspSet, 'both');
    expect(result).toHaveLength(3);
    expect(result[0]).toMatchObject({ bare: '401.9', valid: true });
    expect(result[1]).toMatchObject({ bare: '847.2', valid: true });
    expect(result[2]).toMatchObject({ bare: 'Z00.00', valid: null });
  });

  it('validates em-dash separated ICD-9 code directly without false amber warning', () => {
    const result = extractIcdCodesValidated('ICD-9 — 847.2', mspSet, 'icd9');
    expect(result).toHaveLength(1);
    expect(result[0].bare).toBe('847.2');
    expect(result[0].valid).toBe(true);
  });

  it('deduplicates repeated codes in legacy notes (identical raw, different prefix, or different case)', () => {
    const setWithV = new Set(['401.9', 'V70.0']);
    const text = [
      'ICD-9 Code: 401.9',
      'Assessment: Hypertension (ICD-9: 401.9)',
      'ICD-9 Code: 401.9 — Essential hypertension',
      'ICD-9 Code: v70.0',
      'ICD-9 Code: V70.0 — Routine general medical exam',
    ].join('\n');
    const result = extractIcdCodesValidated(text, setWithV, 'icd9');
    expect(result).toHaveLength(2);
    expect(result[0]).toMatchObject({
      bare: '401.9',
      valid: true,
      description: 'Essential hypertension',
    });
    expect(result[1]).toMatchObject({
      bare: 'v70.0',
      valid: true,
      description: 'Routine general medical exam',
    });
  });

  it('keeps ICD-9 and ICD-10 entries with the same bare code distinct in both mode', () => {
    const setWithE = new Set(['E01']);
    const text = 'ICD-9 Code: E01\nICD-10 Code: E01';
    const result = extractIcdCodesValidated(text, setWithE, 'both');
    expect(result).toHaveLength(2);
    expect(result[0].valid).toBe(true);
    expect(result[1].valid).toBeNull();
  });

  it('keeps legacy descriptions scoped to each code system when bare codes overlap', () => {
    const rows = extractIcdCodesValidated(
      'ICD-9 Code: E02 — Eye diagnosis\nICD-10 Code: E02 — Thyroid diagnosis',
      new Set(['E02']), 'both',
    );
    expect(rows.map((row) => row.description)).toEqual(['Eye diagnosis', 'Thyroid diagnosis']);

    const withoutTitle = extractIcdCodesValidated(
      'ICD-9 Code: E02 — Eye diagnosis\nICD-10 Code: E02',
      new Set(['E02']), 'both',
    );
    expect(withoutTitle[1].description).toBeNull();
  });
});

describe('extractIcdDescriptions', () => {
  it('captures the per-line "code — description" form the SOAP prompt emits', () => {
    const text = 'Assessment: back pain\n\nICD-9 Code: 847.2 — Sprain of lumbar\nICD-9 Code: 724.5 — Lumbago';
    const map = extractIcdDescriptions(text);
    expect(map.get('847.2')).toBe('Sprain of lumbar');
    expect(map.get('724.5')).toBe('Lumbago');
  });

  it('accepts a plain hyphen as the code/description separator', () => {
    const map = extractIcdDescriptions('ICD-9 - 847.2 - Sprain of lumbar');
    expect(map.get('847.2')).toBe('Sprain of lumbar');
  });

  it('accepts the colon-less "ICD9 847.2 — desc" variant', () => {
    const map = extractIcdDescriptions('ICD9 847.2 — Sprain of lumbar');
    expect(map.get('847.2')).toBe('Sprain of lumbar');
  });

  it('accepts leading bullet/numbered prefixes and parenthesized or colon descriptions', () => {
    const text = [
      '- ICD-9 Code: 847.2 — Lumbar sprain',
      '* ICD-9 Code: 724.5 (Lumbago)',
      '• ICD-9 Code: 401.9: Essential hypertension',
      '1. ICD-9 Codes: 250.0 (Diabetes mellitus)',
      'ICD-9 Code: v70.0: Routine exam',
    ].join('\n');
    const map = extractIcdDescriptions(text);
    expect(map.get('847.2')).toBe('Lumbar sprain');
    expect(map.get('724.5')).toBe('Lumbago');
    expect(map.get('401.9')).toBe('Essential hypertension');
    expect(map.get('250.0')).toBe('Diabetes mellitus');
    expect(map.get('V70.0')).toBe('Routine exam');
  });

  it('ignores bulleted stray prose mentioning ICD-9 codes', () => {
    const map = extractIcdDescriptions('- ICD-9 codes were reviewed.');
    expect(map.size).toBe(0);
  });

  it('skips description-less code lines (inline mentions)', () => {
    // Inline "(ICD-9: 250.0)" and bare "ICD-9 Code: 401.9" lines carry no
    // description — they must not seed the map with junk.
    const map = extractIcdDescriptions('(ICD-9: 250.0)\nICD-9 Code: 401.9');
    expect(map.size).toBe(0);
  });

  it('keeps the first description when a code line repeats', () => {
    const map = extractIcdDescriptions(
      'ICD-9 Code: 847.2 — Sprain of lumbar\nICD-9 Code: 847.2 — Duplicate',
    );
    expect(map.get('847.2')).toBe('Sprain of lumbar');
    expect(map.size).toBe(1);
  });

  it('does not treat ordinary dashed prose lines as code descriptions', () => {
    const map = extractIcdDescriptions('1. Ibuprofen 400 mg — take with food');
    expect(map.size).toBe(0);
  });

  it('returns an empty map for empty text', () => {
    expect(extractIcdDescriptions('').size).toBe(0);
  });
});

describe('extractIcdCodesValidated — bare code + explaining title', () => {
  const mspSet = new Set(['847.2', '001.0']);
  const mspDescs = new Map([
    ['847.2', 'LUMBAR'],
    ['001.0', 'CHOLERA DUE TO VIBRIO CHOLERAE'],
    ['V70.0', 'ROUTINE GENERAL MEDICAL EXAMINATION'],
  ]);

  it('exposes the bare (prefix-stripped) code for chip display', () => {
    const result = extractIcdCodesValidated('ICD-9 Code: 847.2', mspSet);
    expect(result[0].bare).toBe('847.2');
    expect(result[0].raw).toBe('ICD-9 Code: 847.2');
  });

  it('uses the note description when the note carries one', () => {
    const text = 'ICD-9 Code: 847.2 — Sprain of lumbar';
    const result = extractIcdCodesValidated(text, mspSet, 'icd9', mspDescs);
    expect(result[0].description).toBe('Sprain of lumbar');
  });

  it('falls back to the official MSP description, softened to title case', () => {
    // No " — description" in the note; the MSP map is ALL-CAPS.
    const result = extractIcdCodesValidated('(ICD-9: 847.2)', mspSet, 'icd9', mspDescs);
    expect(result[0].description).toBe('Lumbar');
  });

  it('note description wins over the MSP description', () => {
    const text = 'ICD-9 Code: 847.2 — Sprain of lumbar';
    const result = extractIcdCodesValidated(text, mspSet, 'icd9', mspDescs);
    expect(result[0].description).toBe('Sprain of lumbar');
  });

  it('MSP fallback matches the zero-padded form of a trimmed code', () => {
    // Note emits "1.0", the MSP map keys "001.0" — description must still
    // resolve (normalizedForms lookup).
    const result = extractIcdCodesValidated('ICD-9 Code: 1.0', mspSet, 'icd9', mspDescs);
    expect(result[0].description).toBe('Cholera Due To Vibrio Cholerae');
  });

  it('description is null when neither source has the code', () => {
    const result = extractIcdCodesValidated('ICD-9 Code: 999.99', mspSet, 'icd9', mspDescs);
    expect(result[0].description).toBeNull();
  });

  it('description is null for a no-description ICD-10 code (no bundled list)', () => {
    const result = extractIcdCodesValidated('ICD-10 Code: Z00.00', mspSet, 'both', mspDescs);
    expect(result[0].description).toBeNull();
  });

  it('works without an MSP map (note descriptions only)', () => {
    const result = extractIcdCodesValidated('ICD-9 Code: 847.2 — Sprain of lumbar', mspSet);
    expect(result[0].description).toBe('Sprain of lumbar');
    const bare = extractIcdCodesValidated('(ICD-9: 847.2)', mspSet);
    expect(bare[0].description).toBeNull();
  });

  it('title-case softening keeps alphanumerics like B12 intact', () => {
    const descs = new Map([['266.2', 'OTHER B-COMPLEX DEFICIENCIES']]);
    const result = extractIcdCodesValidated('ICD-9 Code: 266.2', null, 'icd9', descs);
    expect(result[0].description).toBe('Other B-Complex Deficiencies');
  });

  it('formats parent-qualified MSP descriptions and possessives cleanly', () => {
    const descs = new Map([
      ['401.9', 'ESSENTIAL HYPERTENSION: NOT SPECIFIED AS MALIGNANT OR BENIGN'],
      ['847.2', 'SPRAINS AND STRAINS OF OTHER AND UNSPECIFIED PARTS OF BACK: LUMBAR'],
      ['040.2', "WHIPPLE'S DISEASE"],
      ['002.1', "PARATYPHOID FEVER 'A'"],
    ]);
    const text = [
      'ICD-9 Code: 401.9',
      'ICD-9 Code: 847.2',
      'ICD-9 Code: 040.2',
      'ICD-9 Code: 002.1',
    ].join('\n');
    const result = extractIcdCodesValidated(text, null, 'icd9', descs);
    expect(result[0].description).toBe(
      'Essential Hypertension: Not Specified As Malignant Or Benign',
    );
    expect(result[1].description).toBe(
      'Sprains And Strains Of Other And Unspecified Parts Of Back: Lumbar',
    );
    expect(result[2].description).toBe("Whipple's Disease");
    expect(result[3].description).toBe("Paratyphoid Fever 'A'");
  });

  it('resolves MSP description and validates lowercase alpha codes from note text', () => {
    const set = new Set(['V70.0', '01A', 'E01']);
    const descs = new Map([
      ['V70.0', 'ROUTINE GENERAL MEDICAL EXAMINATION'],
      ['01A', 'COUNSELLING'],
      ['E01', 'EXTERNAL CAUSE'],
    ]);
    const result = extractIcdCodesValidated(
      'ICD-9 Code: v70.0\nICD-9 Code: 01a\nICD-9 Code: e01',
      set,
      'icd9',
      descs,
    );
    expect(result).toHaveLength(3);
    expect(result[0]).toMatchObject({
      bare: 'v70.0',
      valid: true,
      description: 'Routine General Medical Examination',
    });
    expect(result[1]).toMatchObject({ bare: '01a', valid: true, description: 'Counselling' });
    expect(result[2]).toMatchObject({ bare: 'e01', valid: true, description: 'External Cause' });
  });
});

describe('billingCodesLabel', () => {
  it('labels the list for each ICD mode', () => {
    expect(billingCodesLabel('icd9')).toBe('Billing codes (ICD-9)');
    expect(billingCodesLabel('icd10')).toBe('Billing codes (ICD-10)');
    expect(billingCodesLabel('both')).toBe('Billing codes (ICD-9/ICD-10)');
  });

  it('defaults to the BC MSP ICD-9 label', () => {
    expect(billingCodesLabel()).toBe('Billing codes (ICD-9)');
  });

  it('labels persisted codes by their own kinds after the settings mode changes', () => {
    const codes = resolveIcdCodes(
      { icd_codes: [{ code: '401.9', kind: 'icd9' }] },
      null, new Set(['401.9']), 'icd11',
    );
    expect(billingCodesLabel('icd11', codes)).toBe('Billing codes (ICD-9)');

    const mixed = resolveIcdCodes(
      { icd_codes: [{ code: 'BA00', kind: 'icd11' }, { code: 'I10', kind: 'icd10' }] },
      null, null, 'icd9',
    );
    expect(billingCodesLabel('icd9', mixed)).toBe('Billing codes (ICD-10/ICD-11)');
    expect(billingCodesLabel('icd11', [])).toBe('Billing codes (ICD-11)');
  });
});

describe('icdCodeMetadataEntries — metadata.icd_codes type guard', () => {
  it('returns the entries for a new-format recording', () => {
    const metadata = {
      icd_codes: [
        { code: '847.2', description: 'Sprain of lumbar', kind: 'icd9' },
        { code: 'Z00.00', description: null, kind: 'icd10' },
      ],
    };
    const entries = icdCodeMetadataEntries(metadata);
    expect(entries).not.toBeNull();
    expect(entries).toHaveLength(2);
    expect(entries?.[0].code).toBe('847.2');
  });

  it('returns null when the key is absent (legacy recording)', () => {
    expect(icdCodeMetadataEntries({ context: 'prior visit' })).toBeNull();
  });

  it('treats an empty array as present (zero-code new-format recording)', () => {
    // The backend writes [] even when no codes were selected — that must
    // NOT fall through to mining a (code-free) note.
    expect(icdCodeMetadataEntries({ icd_codes: [] })).toEqual([]);
  });

  it('returns null for absent or non-array payloads (legacy fallback)', () => {
    expect(icdCodeMetadataEntries(null)).toBeNull();
    expect(icdCodeMetadataEntries('nope')).toBeNull();
    expect(icdCodeMetadataEntries({ icd_codes: '847.2' })).toBeNull();
    expect(icdCodeMetadataEntries({ context: 'prior' })).toBeNull();
  });

  it('drops malformed entries instead of crashing or rejecting the array', () => {
    // Regression (bug review 2026-08-31): a non-string `description` used
    // to reach `description?.trim()` in the mapper and crash the render.
    // `(5)?.trim()` throws — optional chaining only guards null/undefined.
    expect(icdCodeMetadataEntries({ icd_codes: [{ code: 847 }] })).toEqual([]);
    expect(icdCodeMetadataEntries({ icd_codes: [null] })).toEqual([]);
    expect(icdCodeMetadataEntries({ icd_codes: [{ code: '847.2', description: 5 }] })).toEqual([]);
    // Valid siblings survive alongside dropped entries.
    expect(
      icdCodeMetadataEntries({
        icd_codes: [
          { code: '847.2', description: 5 },        // bad description → dropped
          { code: 'wrong', kind: 'garbage' },        // bad kind → dropped
          { code: '' },                              // empty code → dropped
          { code: '724.5', description: 'Lumbago', kind: 'icd9' },
        ],
      }),
    ).toEqual([{ code: '724.5', description: 'Lumbago', kind: 'icd9' }]);
  });

  it('accepts null/absent descriptions and kinds', () => {
    expect(
      icdCodeMetadataEntries({ icd_codes: [{ code: 'Z00.00', description: null, kind: 'icd10' }] }),
    ).toEqual([{ code: 'Z00.00', description: null, kind: 'icd10' }]);
    expect(icdCodeMetadataEntries({ icd_codes: [{ code: '847.2' }] })).toEqual([
      { code: '847.2', description: undefined, kind: undefined },
    ]);
  });
});

describe('icdCodesFromMetadata — structured codes to list rows', () => {
  const mspSet = new Set(['847.2', 'V70.0']);
  const mspDescs = new Map([
    ['847.2', 'LUMBAR'],
    ['V70.0', 'ROUTINE GENERAL MEDICAL EXAMINATION'],
  ]);

  it('validates icd9 entries against the MSP set and keeps their titles', () => {
    const rows = icdCodesFromMetadata(
      [{ code: '847.2', description: 'Sprain of lumbar', kind: 'icd9' }],
      mspSet,
      'icd9',
      mspDescs,
    );
    expect(rows[0].bare).toBe('847.2');
    expect(rows[0].valid).toBe(true);
    expect(rows[0].description).toBe('Sprain of lumbar');
  });

  it('flags off-list icd9 codes as invalid (amber)', () => {
    const rows = icdCodesFromMetadata([{ code: '999.99', kind: 'icd9' }], mspSet, 'icd9');
    expect(rows[0].valid).toBe(false);
  });

  it('renders icd10 entries neutral (no bundled list)', () => {
    const rows = icdCodesFromMetadata([{ code: 'Z00.00', kind: 'icd10' }], mspSet, 'both');
    expect(rows[0].valid).toBeNull();
  });

  it('validates persisted icd9 entries against ICD-9 even after switching Settings to icd10 or icd11', () => {
    // Persisted entries always validate against their own stored `entry.kind`.
    const rows10 = icdCodesFromMetadata([{ code: '847.2', kind: 'icd9' }], mspSet, 'icd10');
    expect(rows10[0].kind).toBe('icd9');
    expect(rows10[0].valid).toBe(true);
    const rows11 = icdCodesFromMetadata([{ code: '847.2', kind: 'icd9' }], mspSet, 'icd11');
    expect(rows11[0].kind).toBe('icd9');
    expect(rows11[0].valid).toBe(true);
  });

  it('falls back to the soft MSP description when the entry has none', () => {
    const rows = icdCodesFromMetadata([{ code: '847.2', kind: 'icd9' }], mspSet, 'icd9', mspDescs);
    expect(rows[0].description).toBe('Lumbar');
  });

  it('keys rows by code — duplicate metadata entries render once', () => {
    // Regression (SOAP pipeline review 2026-09-04): the Rust two-pass
    // extractor could emit the same code twice (standalone line + mid-line
    // occurrence); metadata synced from an older peer can still carry
    // duplicates. The list must render one row, keeping the first
    // occurrence's description.
    const rows = icdCodesFromMetadata(
      [
        { code: '847.2', description: 'Sprain of lumbar', kind: 'icd9' },
        { code: '847.2', description: null, kind: 'icd9' },
      ],
      mspSet,
      'icd9',
      mspDescs,
    );
    expect(rows).toHaveLength(1);
    expect(rows[0].description).toBe('Sprain of lumbar');
  });

  it('backfills a missing description from a later duplicate', () => {
    const rows = icdCodesFromMetadata(
      [
        { code: '847.2', description: null, kind: 'icd9' },
        { code: '847.2', description: 'Sprain of lumbar', kind: 'icd9' },
      ],
      mspSet,
      'icd9',
    );
    expect(rows).toHaveLength(1);
    expect(rows[0].description).toBe('Sprain of lumbar');
  });

  it('missing kind defaults to icd9 treatment', () => {
    const rows = icdCodesFromMetadata([{ code: '847.2' }], mspSet, 'icd9');
    expect(rows[0].valid).toBe(true);
    expect(rows[0].raw).toBe('ICD-9 Code: 847.2');
  });

  it('valid=null when the set is not loaded', () => {
    const rows = icdCodesFromMetadata([{ code: '847.2', kind: 'icd9' }], null, 'icd9');
    expect(rows[0].valid).toBeNull();
  });

  it('validates and deduplicates lowercase alpha codes case-insensitively', () => {
    const rows = icdCodesFromMetadata(
      [
        { code: 'v70.0', description: null, kind: 'icd9' },
        { code: 'V70.0', description: 'Routine exam', kind: 'icd9' },
      ],
      mspSet,
      'icd9',
    );
    expect(rows).toHaveLength(1);
    expect(rows[0].valid).toBe(true);
    expect(rows[0].description).toBe('Routine exam');

    const withMspDesc = icdCodesFromMetadata(
      [{ code: 'v70.0', kind: 'icd9' }],
      mspSet,
      'icd9',
      mspDescs,
    );
    expect(withMspDesc[0].valid).toBe(true);
    expect(withMspDesc[0].description).toBe('Routine General Medical Examination');
  });

  it('keeps ICD-9 and ICD-10 entries with the same bare code distinct in both mode', () => {
    const setWithE = new Set(['E01']);
    const rows = icdCodesFromMetadata(
      [
        { code: 'E01', description: 'ICD-9 external cause', kind: 'icd9' },
        { code: 'E01', description: 'ICD-10 iodine deficiency', kind: 'icd10' },
      ],
      setWithE,
      'both',
    );
    expect(rows).toHaveLength(2);
    expect(rows[0]).toMatchObject({ raw: 'ICD-9 Code: E01', valid: true });
    expect(rows[1]).toMatchObject({ raw: 'ICD-10 Code: E01', valid: null });
  });
});

describe('resolveIcdCodes — metadata first, note text fallback', () => {
  const mspSet = new Set(['847.2']);

  it('uses metadata codes when present, ignoring the (code-free) note', () => {
    const metadata = {
      icd_codes: [{ code: '847.2', description: 'Sprain of lumbar', kind: 'icd9' }],
    };
    const rows = resolveIcdCodes(metadata, 'Subjective:\n- back pain', mspSet, 'icd9');
    expect(rows).toHaveLength(1);
    expect(rows[0].bare).toBe('847.2');
    expect(rows[0].description).toBe('Sprain of lumbar');
  });

  it('mines the note text for legacy recordings without the metadata key', () => {
    const note = 'ICD-9 Code: 847.2 — Sprain of lumbar\n\nSubjective:\n- pain';
    const rows = resolveIcdCodes({ context: 'prior' }, note, mspSet, 'icd9');
    expect(rows).toHaveLength(1);
    expect(rows[0].bare).toBe('847.2');
    expect(rows[0].description).toBe('Sprain of lumbar');
  });

  it('empty metadata array wins over note mining (new-format marker)', () => {
    const note = 'ICD-9 Code: 847.2 — Sprain of lumbar';
    const rows = resolveIcdCodes({ icd_codes: [] }, note, mspSet, 'icd9');
    expect(rows).toEqual([]);
  });

  it('returns [] with neither source', () => {
    expect(resolveIcdCodes(null, null, mspSet, 'icd9')).toEqual([]);
    expect(resolveIcdCodes({}, null, mspSet, 'icd9')).toEqual([]);
  });
});

describe('ICD-10-CM & WHO ICD-11 MMS grammar parity (unit U4)', () => {
  it('validates and normalizes ICD-10-CM codes including Chapter U and dotless 7-char codes', () => {
    expect(isValidIcd10Syntax('U07.1')).toBe(true);
    expect(isValidIcd10Syntax('u07.1')).toBe(true);
    expect(isValidIcd10Syntax('I10')).toBe(true);
    expect(isValidIcd10Syntax('E11.9')).toBe(true);
    expect(isValidIcd10Syntax('S06.0X1A')).toBe(true);
    expect(isValidIcd10Syntax('S060X1A')).toBe(true);
    expect(isValidIcd10Syntax('QA0.0101')).toBe(true);
    expect(normalizeIcd10Code('s060x1a')).toBe('S06.0X1A');
    expect(normalizeIcd10Code('u07.1')).toBe('U07.1');

    // Reject stray prose / invalid shapes
    expect(isValidIcd10Syntax('COVID')).toBe(false);
    expect(isValidIcd10Syntax('HYPERTENSION')).toBe(false);
    expect(isValidIcd10Syntax('123.4')).toBe(false);
    expect(isValidIcd10Syntax('')).toBe(false);
  });

  it('validates WHO ICD-11 MMS stems, extensions, and postcoordinated clusters strictly', () => {
    // Valid stems
    expect(isValidIcd11StemSyntax('1A00')).toBe(true);
    expect(isValidIcd11StemSyntax('5A11')).toBe(true);
    expect(isValidIcd11StemSyntax('BA00')).toBe(true);
    expect(isValidIcd11StemSyntax('BA41.0')).toBe(true);
    expect(isValidIcd11StemSyntax('5B5F')).toBe(true);
    expect(isValidIcd11StemSyntax('ME84.2')).toBe(true);

    // Valid Chapter X extensions (valid as extension, INVALID as standalone stem or cluster)
    expect(isValidIcd11ExtensionSyntax('XA7RE3')).toBe(true);
    expect(isValidIcd11ExtensionSyntax('XA7NQ7')).toBe(true);
    expect(isValidIcd11ExtensionSyntax('XN6P4')).toBe(true);
    expect(isValidIcd11ExtensionSyntax('XK9K')).toBe(true);
    expect(isValidIcd11StemSyntax('XA7RE3')).toBe(false);
    expect(isValidIcd11ClusterSyntax('XA7RE3')).toBe(false);
    expect(isValidIcd11ClusterSyntax('XN6P4')).toBe(false);

    // Valid postcoordinated clusters
    expect(isValidIcd11ClusterSyntax('BA41.0&XA7RE3&XA7NQ7')).toBe(true);
    expect(isValidIcd11ClusterSyntax('5A11/8B20')).toBe(true);
    expect(isValidIcd11ClusterSyntax('BA41.0&XA7RE3/5A11&XK9K')).toBe(true);

    // Forbidden I / O in any position
    expect(isValidIcd11StemSyntax('IA00')).toBe(false);
    expect(isValidIcd11StemSyntax('BA0O')).toBe(false);
    expect(isValidIcd11ExtensionSyntax('XI7RE3')).toBe(false);
    expect(isValidIcd11ClusterSyntax('BA41.0&XO7RE3')).toBe(false);

    // Letter in stem position 3 (must be digit 0-9)
    expect(isValidIcd11StemSyntax('BAA0')).toBe(false);
    expect(isValidIcd11ClusterSyntax('BAA0')).toBe(false);

    // Empty components & misplaced extensions / stems
    expect(isValidIcd11ClusterSyntax('BA00&')).toBe(false);
    expect(isValidIcd11ClusterSyntax('/BA00')).toBe(false);
    expect(isValidIcd11ClusterSyntax('BA00/')).toBe(false);
    expect(isValidIcd11ClusterSyntax('BA00//5A11')).toBe(false);
    expect(isValidIcd11ClusterSyntax('BA00&&XK9K')).toBe(false);
    expect(isValidIcd11ClusterSyntax('XK9K&BA00')).toBe(false);
    expect(isValidIcd11ClusterSyntax('BA00/XK9K')).toBe(false);
    expect(isValidIcd11ClusterSyntax('BA00&5A11')).toBe(false);
    expect(isValidIcd11ClusterSyntax('BA41.0 & XA7RE3')).toBe(false);

    // ICD-9 sanity check
    expect(isValidIcd9Syntax('401.9')).toBe(true);
    expect(isValidIcd9Syntax('01A')).toBe(true);
    expect(isValidIcd9Syntax('V70.0')).toBe(true);
    expect(isValidIcd9Syntax('were')).toBe(false);
  });

  it('strips ICD-11 prefixes and labels all four modes', () => {
    expect(stripIcdPrefix('ICD-11 Code: BA41.0&XA7RE3&XA7NQ7')).toBe('BA41.0&XA7RE3&XA7NQ7');
    expect(stripIcdPrefix('ICD11: 1A00')).toBe('1A00');
    expect(stripIcdPrefix('ICD 11 — 5A11')).toBe('5A11');

    expect(billingCodesLabel('icd9')).toBe('Billing codes (ICD-9)');
    expect(billingCodesLabel('icd10')).toBe('Billing codes (ICD-10)');
    expect(billingCodesLabel('icd11')).toBe('Billing codes (ICD-11)');
    expect(billingCodesLabel('both')).toBe('Billing codes (ICD-9/ICD-10)');
  });

  it('accepts kind="icd11" in metadata and validates ICD-10/ICD-11 from reactive validationCache', () => {
    const cache = new Map<string, IcdValidationResult>([
      [
        icdValidationCacheKey('icd10', 'S060X1A'),
        {
          code: 'S060X1A',
          normalized_code: 'S06.0X1A',
          kind: 'icd10',
          valid: true,
          official_description: 'Concussion with loss of consciousness of 30 minutes or less, initial encounter',
          display_description: 'Concussion with loss of consciousness of 30 minutes or less, initial encounter',
          uri: null,
        },
      ],
      [
        icdValidationCacheKey('icd11', 'BA41.0&XA7RE3&XA7NQ7'),
        {
          code: 'BA41.0&XA7RE3&XA7NQ7',
          normalized_code: 'BA41.0&XA7RE3&XA7NQ7',
          kind: 'icd11',
          valid: true,
          official_description: 'Acute ST elevation myocardial infarction',
          display_description: 'Acute ST elevation myocardial infarction; Anterior wall of heart; Left anterior descending coronary artery',
          uri: 'http://id.who.int/icd/entity/1403950890',
        },
      ],
    ]);

    const entries = icdCodeMetadataEntries({
      icd_codes: [
        { code: 'S060X1A', kind: 'icd10' },
        { code: 'BA41.0&XA7RE3&XA7NQ7', kind: 'icd11' },
        { code: 'BAD', kind: 'icd12' },
      ],
    });
    expect(entries).toHaveLength(2);

    const rows = resolveIcdCodes(
      { icd_codes: entries },
      null,
      new Set(['401.9']),
      'icd11',
      null,
      cache,
    );
    expect(rows).toHaveLength(2);
    expect(rows[0]).toMatchObject({
      bare: 'S06.0X1A',
      kind: 'icd10',
      valid: true,
      description: 'Concussion with loss of consciousness of 30 minutes or less, initial encounter',
    });
    expect(rows[1]).toMatchObject({
      bare: 'BA41.0&XA7RE3&XA7NQ7',
      kind: 'icd11',
      valid: true,
      uri: 'http://id.who.int/icd/entity/1403950890',
    });
    expect(rows[1].description).toContain('Anterior wall of heart');
  });
});
