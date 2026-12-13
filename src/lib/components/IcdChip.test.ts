// @vitest-environment jsdom
/**
 * IcdChip — component render tests covering version-specific amber tooltips
 * (ICD-9 BC MSP, ICD-10-CM, WHO ICD-11), neutral state (`valid === null`),
 * and valid state (`valid === true`).
 */
import { describe, it, expect, afterEach } from 'vitest';
import { render, screen, cleanup } from '@testing-library/svelte';
import IcdChip from './IcdChip.svelte';

afterEach(cleanup);

describe('IcdChip tooltip + class behavior', () => {
  it('invalid ICD-9 code shows BC MSP amber warning tooltip', () => {
    render(IcdChip, { code: '999.99', valid: false, kind: 'icd9' });
    const chip = screen.getByText('999.99');
    expect(chip.className).toContain('invalid');
    expect(chip.getAttribute('title')).toBe('Not in BC MSP ICD-9 list — verify before billing');
  });

  it('invalid ICD-10 code shows ICD-10-CM amber warning tooltip', () => {
    render(IcdChip, { code: 'Z99.999', valid: false, kind: 'icd10' });
    const chip = screen.getByText('Z99.999');
    expect(chip.className).toContain('invalid');
    expect(chip.getAttribute('title')).toBe('Not in ICD-10-CM list — verify before billing');
  });

  it('invalid ICD-11 code shows WHO ICD-11 amber warning tooltip', () => {
    render(IcdChip, { code: 'BA99.9', valid: false, kind: 'icd11' });
    const chip = screen.getByText('BA99.9');
    expect(chip.className).toContain('invalid');
    expect(chip.getAttribute('title')).toBe('Not in WHO ICD-11 list — verify before billing');
  });

  it('neutral code (valid===null) shows default or custom neutralTooltip without invalid class', () => {
    render(IcdChip, { code: 'U07.1', valid: null, kind: 'icd10' });
    const chip = screen.getByText('U07.1');
    expect(chip.className).not.toContain('invalid');
    expect(chip.getAttribute('title')).toBe('Validation unavailable');
  });

  it('valid code (valid===true) has empty tooltip and no invalid class', () => {
    render(IcdChip, { code: 'BA41.0&XA7RE3', valid: true, kind: 'icd11' });
    const chip = screen.getByText('BA41.0&XA7RE3');
    expect(chip.className).not.toContain('invalid');
    expect(chip.getAttribute('title')).toBe('');
  });
});
