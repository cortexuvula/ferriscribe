import { describe, it, expect } from 'vitest';
import { orpIndex } from './engine';
import { baseDelayMs, delayMs, type Token } from './engine';
import { tokenize, extractIcdCodes } from './engine';
import { preprocessSoap } from './engine';
import { detectSections, type Section } from './engine';

describe('orpIndex', () => {
  it('returns 0 for words of length 1-3', () => {
    expect(orpIndex('I')).toBe(0);
    expect(orpIndex('to')).toBe(0);
    expect(orpIndex('the')).toBe(0);
  });

  it('returns 1 for words of length 4-5', () => {
    expect(orpIndex('hope')).toBe(1);
    expect(orpIndex('heart')).toBe(1);
  });

  it('returns 2 for words of length 6-9', () => {
    expect(orpIndex('doctor')).toBe(2);
    expect(orpIndex('medicine')).toBe(2);
    expect(orpIndex('prescribe')).toBe(2);
  });

  it('returns 3 for words of length 10+', () => {
    expect(orpIndex('hypertension')).toBe(3);
    expect(orpIndex('cardiovascular')).toBe(3);
  });

  it('ignores trailing punctuation', () => {
    expect(orpIndex('hope.')).toBe(1);
    expect(orpIndex('doctor,')).toBe(2);
    expect(orpIndex('well!')).toBe(1);
  });

  it('returns 0 for empty string', () => {
    expect(orpIndex('')).toBe(0);
  });
});

describe('baseDelayMs', () => {
  it('returns 200 for 300 WPM', () => {
    expect(baseDelayMs(300)).toBe(200);
  });
  it('returns 600 for 100 WPM', () => {
    expect(baseDelayMs(100)).toBe(600);
  });
  it('returns 100 for 600 WPM', () => {
    expect(baseDelayMs(600)).toBe(100);
  });
});

describe('delayMs', () => {
  const base = 200;
  it('word: 1.0x', () => {
    const t: Token = { word: 'patient', kind: 'word' };
    expect(delayMs(t, base)).toBe(200);
  });
  it('clause: 1.5x', () => {
    const t: Token = { word: 'patient,', kind: 'clause' };
    expect(delayMs(t, base)).toBe(300);
  });
  it('sentence: 2.5x', () => {
    const t: Token = { word: 'fine.', kind: 'sentence' };
    expect(delayMs(t, base)).toBe(500);
  });
  it('header: 3.0x', () => {
    const t: Token = { word: 'Subjective:', kind: 'header' };
    expect(delayMs(t, base)).toBe(600);
  });
});

describe('tokenize', () => {
  it('classifies plain words', () => {
    const t = tokenize('the patient reports');
    expect(t.map((x) => x.kind)).toEqual(['word', 'word', 'word']);
    expect(t.map((x) => x.word)).toEqual(['the', 'patient', 'reports']);
  });

  it('classifies clause punctuation', () => {
    const t = tokenize('feels well, no complaints');
    expect(t[1]).toEqual({ word: 'well,', kind: 'clause' });
  });

  it('classifies sentence terminators', () => {
    const t = tokenize('He is fine. She is unwell!');
    expect(t[2]).toEqual({ word: 'fine.', kind: 'sentence' });
    expect(t[5]).toEqual({ word: 'unwell!', kind: 'sentence' });
  });

  it('classifies SOAP headers as header kind', () => {
    const t = tokenize('Subjective: the patient reports');
    expect(t[0]).toEqual({ word: 'Subjective:', kind: 'header' });
  });

  it('treats markdown-bold headers as headers', () => {
    const t = tokenize('**Objective:** vitals stable');
    expect(t[0].kind).toBe('header');
  });

  it('does not classify non-SOAP trailing-colon words as header', () => {
    const t = tokenize('Time: 09:30 today');
    expect(t[0].kind).not.toBe('header');
  });

  it('preserves order and word count', () => {
    const t = tokenize('one two three four.');
    expect(t.length).toBe(4);
    expect(t[3]).toEqual({ word: 'four.', kind: 'sentence' });
  });
});

describe('preprocessSoap', () => {
  it('strips ICD-10 codes in parens', () => {
    const out = preprocessSoap('Hypertension (ICD-10: I10)');
    expect(out).not.toMatch(/ICD-10/);
    expect(out).not.toMatch(/I10/);
    expect(out).toContain('Hypertension');
  });

  it('strips ICD-9 codes', () => {
    const out = preprocessSoap('Diabetes (ICD-9: 250.00)');
    expect(out).not.toMatch(/ICD-9/);
    expect(out).not.toMatch(/250/);
  });

  it('strips "Not discussed" lines', () => {
    const out = preprocessSoap(
      'Chief complaint: fatigue\nFamily history: Not discussed\nSocial history: smoker'
    );
    expect(out).not.toMatch(/Not discussed/);
    expect(out).toContain('fatigue');
    expect(out).toContain('smoker');
  });

  it('strips leading bullets and dashes', () => {
    const out = preprocessSoap('- headache\n• nausea\n* vomiting');
    expect(out).not.toMatch(/^[-•*]\s/m);
    expect(out).toContain('headache');
    expect(out).toContain('nausea');
    expect(out).toContain('vomiting');
  });

  it('leaves clean text untouched', () => {
    const clean = 'Patient reports chest pain.';
    expect(preprocessSoap(clean)).toBe(clean);
  });

  it('strips ICD-9 Code: format from SOAP template output', () => {
    const out = preprocessSoap('ICD-9 Code: V70.0\n\nSubjective:\n- Chief complaint: cough');
    expect(out).not.toMatch(/ICD-9/);
    expect(out).not.toMatch(/V70/);
    expect(out).toContain('Subjective');
  });

  it('strips ICD-10 Code: format from SOAP template output', () => {
    const out = preprocessSoap('ICD-10 Code: Z00.00\n\nSubjective:\n- Chief complaint: wellness');
    expect(out).not.toMatch(/ICD-10/);
    expect(out).not.toMatch(/Z00/);
  });

  it('strips full 3-code block without leaving orphaned descriptions (F13)', () => {
    // The prompt now emits up to 3 per-code lines. preprocessSoap must
    // strip the WHOLE line (including " — <description>") so the RSVP
    // reader doesn't show orphaned fragments glued together.
    const block = [
      'ICD-9 Code: 272.0 — Pure hypercholesterolemia',
      'ICD-9 Code: 266.2 — Other B-complex deficiencies',
      'ICD-9 Code: V70.0 — Routine general medical exam',
      '',
      'Subjective:',
      'Chief complaint: cough',
    ].join('\n');
    const out = preprocessSoap(block);
    expect(out).not.toMatch(/ICD-9/);
    expect(out).not.toMatch(/cholesterol/i);
    expect(out).not.toMatch(/deficiencies/i);
    expect(out).toMatch(/Subjective:/);
  });

  it('strips mixed ICD-9 and ICD-10 code lines together', () => {
    // Both versions must be stripped by preprocessSoap — a regression
    // where ICD_LINE_RE matched only one version would leak the other.
    const text = [
      'ICD-9 Code: 401.9',
      'ICD-10 Code: I10',
      '',
      'Subjective: HTN',
    ].join('\n');
    const out = preprocessSoap(text);
    expect(out).not.toMatch(/ICD-9/);
    expect(out).not.toMatch(/ICD-10/);
    expect(out).not.toMatch(/401/);
    expect(out).not.toMatch(/I10/);
  });

  it('strips indented ICD code lines', () => {
    // ICD_LINE_RE tolerates leading whitespace/indentation.
    const out = preprocessSoap('  ICD-9 Code: 401.9 — Hypertension\n\nSubjective:');
    expect(out).not.toMatch(/ICD-9/);
    expect(out).not.toMatch(/401/);
  });

  it('strips bulleted, numbered, parenthesized, and colon-description ICD lines', () => {
    const block = [
      '- ICD-9 Code: 847.2 — Lumbar sprain',
      '* ICD-9 Code: 724.5 (Lumbago)',
      '• ICD-9 Code: 401.9: Essential hypertension',
      '1. ICD-9 Codes: 250.0 (Diabetes mellitus)',
      '',
      'Subjective:',
      '- Chief complaint: back pain',
      '- ICD-9 codes were reviewed.',
    ].join('\n');
    const out = preprocessSoap(block);
    expect(out).not.toMatch(/847\.2|724\.5|401\.9|250\.0/);
    expect(out).not.toMatch(/Lumbar sprain|Lumbago|Essential hypertension|Diabetes mellitus/);
    expect(out).toContain('Subjective:');
    expect(out).toContain('Chief complaint: back pain');
    expect(out).toContain('ICD-9 codes were reviewed.');
  });

  it('extracts code followed immediately by newline', () => {
    // The regex trailing \s* is greedy and could consume the newline;
    // extraction must still return the code cleanly.
    const codes = extractIcdCodes('ICD-9: 401.9\nSubjective');
    expect(codes).toHaveLength(1);
    expect(codes[0]).toMatch(/401\.9/);
  });

  it('extracts multiple codes on one line', () => {
    const codes = extractIcdCodes('Codes: ICD-9: 401.9 ICD-9: 250.0 done');
    expect(codes.length).toBe(2);
  });

  it('handles empty string input', () => {
    expect(extractIcdCodes('')).toEqual([]);
    expect(preprocessSoap('')).toBe('');
  });
});

describe('extractIcdCodes', () => {
  it('extracts ICD-9 Code: format from SOAP template output', () => {
    const codes = extractIcdCodes('ICD-9 Code: 401.9\n\nSubjective:\n- Chief complaint: headache');
    expect(codes).toContain('ICD-9 Code: 401.9');
  });

  it('extracts ICD-10 Code: format from SOAP template output', () => {
    const codes = extractIcdCodes('ICD-10 Code: I10\n\nSubjective:\n- Chief complaint: hypertension');
    expect(codes).toContain('ICD-10 Code: I10');
  });

  it('extracts inline ICD codes in parentheses', () => {
    const codes = extractIcdCodes('Hypertension (ICD-9: 401.9)');
    expect(codes).toContain('ICD-9: 401.9');
  });

  it('extracts inline ICD-10 codes in brackets', () => {
    const codes = extractIcdCodes('Diabetes [ICD-10: E11.9]');
    expect(codes).toContain('ICD-10: E11.9');
  });

  it('extracts multiple codes', () => {
    const text = 'ICD-9 Code: 401.9\nICD-10 Code: I10\n\nSubjective:\n- hypertension (ICD-9: 401.1)';
    const codes = extractIcdCodes(text);
    expect(codes.length).toBe(3);
  });

  it('returns empty array when no ICD codes present', () => {
    const codes = extractIcdCodes('Subjective:\n- Chief complaint: cough');
    expect(codes).toEqual([]);
  });

  it('extracts BC MSP alpha-suffix codes without dropping the trailing letter', () => {
    // BUG-3 regression: 01A, 10A etc. must keep the trailing alpha, else
    // they fail MSP validation and render a false billing warning.
    const codes = extractIcdCodes('ICD-9 Code: 01A');
    expect(codes).toContain('ICD-9 Code: 01A');
    expect(codes[0]).toMatch(/01A$/);
  });

  it('extracts ICD9 without hyphen (F14 robustness)', () => {
    expect(extractIcdCodes('ICD9: 401.9')).toContain('ICD9: 401.9');
  });

  it('extracts with dash separator instead of colon (F14 robustness)', () => {
    expect(extractIcdCodes('ICD-9 - 847.2')).toContain('ICD-9 - 847.2');
    expect(extractIcdCodes('ICD-9 — 847.2')).toContain('ICD-9 — 847.2');
  });

  it('extracts with no space after colon (F14 robustness)', () => {
    expect(extractIcdCodes('ICD-9:401.9')).toContain('ICD-9:401.9');
  });

  it('extracts space-separated, plural Codes, bulleted, and parenthesized/colon description lines', () => {
    expect(extractIcdCodes('ICD 9: 401.9')).toEqual(['ICD 9: 401.9']);
    expect(extractIcdCodes('ICD-9 Codes: 401.9')).toEqual(['ICD-9 Codes: 401.9']);
    expect(extractIcdCodes('- ICD-9 Code: 847.2 (Lumbar sprain)')).toEqual(['ICD-9 Code: 847.2']);
    expect(extractIcdCodes('1. ICD-9 Code: 847.2: Lumbar sprain')).toEqual(['ICD-9 Code: 847.2']);
    expect(extractIcdCodes('Hypertension ICD-9: 401.9.')).toEqual(['ICD-9: 401.9']);
  });

  it('extracts and strips ICD-10-CM (U07.1, S06.0X1A, dotless S060X1A) and WHO ICD-11 stems/clusters', () => {
    expect(extractIcdCodes('ICD-10 Code: U07.1 — COVID-19')).toEqual(['ICD-10 Code: U07.1']);
    expect(extractIcdCodes('ICD-10 Code: S06.0X1A — Concussion')).toEqual(['ICD-10 Code: S06.0X1A']);
    expect(extractIcdCodes('ICD-10 Code: S060X1A — Concussion')).toEqual(['ICD-10 Code: S060X1A']);
    expect(extractIcdCodes('ICD-11 Code: 1A00 — Cholera')).toEqual(['ICD-11 Code: 1A00']);
    expect(extractIcdCodes('ICD-11 Code: BA41.0&XA7RE3&XA7NQ7 — Anterior STEMI')).toEqual([
      'ICD-11 Code: BA41.0&XA7RE3&XA7NQ7',
    ]);
    expect(extractIcdCodes('ICD-11: 5A11/8B20')).toEqual(['ICD-11: 5A11/8B20']);

    const stripped = preprocessSoap(
      [
        'ICD-11 Code: BA41.0&XA7RE3&XA7NQ7 — Anterior STEMI',
        'ICD-10 Code: U07.1 — COVID-19',
        '',
        'Subjective:',
        'Chest pain [ICD-11: BA00] and fever (ICD-10: S060X1A).',
        'ICD-11 codes were reviewed.',
      ].join('\n'),
    );
    expect(stripped).not.toMatch(/BA41\.0|XA7RE3|U07\.1|BA00|S060X1A/);
    expect(stripped).toContain('Subjective:');
    expect(stripped).toContain('Chest pain and fever.');
    expect(stripped).toContain('ICD-11 codes were reviewed.');
  });

  it('rejects stray prose and malformed ICD-11 tokens (I/O, pos-3 letter, empty components, misplaced extensions)', () => {
    expect(extractIcdCodes('ICD-11 codes were discussed.')).toEqual([]);
    expect(extractIcdCodes('ICD-11: IA00')).toEqual([]);
    expect(extractIcdCodes('ICD-11: BA0O')).toEqual([]);
    expect(extractIcdCodes('ICD-11: BAA0')).toEqual([]);
    expect(extractIcdCodes('ICD-11: XK9K')).toEqual([]);
    expect(extractIcdCodes('ICD-11: XN6P4')).toEqual([]);
    expect(extractIcdCodes('ICD-11: BA00&')).toEqual([]);
    expect(extractIcdCodes('ICD-11: /BA00')).toEqual([]);
    expect(extractIcdCodes('ICD-11: BA00//5A11')).toEqual([]);
    expect(extractIcdCodes('ICD-11: BA00&&XK9K')).toEqual([]);
    expect(extractIcdCodes('ICD-11: XK9K&BA00')).toEqual([]);
    expect(extractIcdCodes('ICD-11: BA00/XK9K')).toEqual([]);
    expect(extractIcdCodes('ICD-11: BA00&5A11')).toEqual([]);
  });
});

describe('detectSections', () => {
  it('returns [] when no headers present', () => {
    expect(detectSections('just some prose')).toEqual([]);
  });

  it('finds all seven SOAP headers case-insensitively', () => {
    const text = [
      'Subjective:',
      'patient reports fatigue',
      'OBJECTIVE:',
      'BP 140/90',
      'assessment:',
      'hypertension',
      'Plan:',
      'start lisinopril',
    ].join('\n');
    const sections = detectSections(text);
    expect(sections.map((s: Section) => s.name)).toEqual([
      'Subjective',
      'Objective',
      'Assessment',
      'Plan',
    ]);
  });

  it('tolerates markdown bold around the header', () => {
    const sections = detectSections('**Subjective:** patient reports fatigue');
    expect(sections.length).toBe(1);
    expect(sections[0].name).toBe('Subjective');
  });

  it('counts words per section', () => {
    const text = 'Subjective: a b c\nObjective: d e';
    const sections = detectSections(text);
    expect(sections[0].wordCount).toBe(3); // a, b, c (header not counted)
    expect(sections[1].wordCount).toBe(2); // d, e
  });

  it('reports start and end word indices', () => {
    const text = 'Subjective: a b c\nObjective: d e';
    const sections = detectSections(text);
    // tokens: [Subjective:, a, b, c, Objective:, d, e] — indices 0..6
    expect(sections[0].startWordIndex).toBe(0);
    expect(sections[0].endWordIndex).toBe(4); // exclusive
    expect(sections[1].startWordIndex).toBe(4);
    expect(sections[1].endWordIndex).toBe(7);
  });
});
