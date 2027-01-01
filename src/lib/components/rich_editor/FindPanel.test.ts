// @vitest-environment jsdom
// src/lib/components/rich_editor/FindPanel.test.ts
// Regression and functional tests for RichEditor's Find & Replace panel with
// clinical punctuation (regex metacharacters, partial typing, navigation, case
// sensitivity, replace, and replace-all). All inputs are synthetic test data.
import { cleanup, fireEvent, render, screen } from '@testing-library/svelte';
import { tick } from 'svelte';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { Editor } from '@tiptap/core';
import type {} from '@sereneinserenade/tiptap-search-and-replace';
import RichEditor from '../RichEditor.svelte';

vi.mock('./spellcheck/spellchecker', () => ({
  getSpellchecker: () => ({ load: async () => {}, check: () => true, checkWord: () => true }),
}));

afterEach(cleanup);

function realEditor(): Editor {
  return (document.querySelector('.ProseMirror') as HTMLElement & { editor: Editor }).editor;
}

function hitElements(): HTMLElement[] {
  return Array.from(document.querySelectorAll('.rich-editor-search-hit'));
}

function currentHitIndex(): number {
  return hitElements().findIndex((el) => el.classList.contains('rich-editor-search-hit-current'));
}

async function openFindPanel(): Promise<HTMLInputElement> {
  const findBtn = screen.getByRole('button', { name: 'Find and Replace' });
  await fireEvent.click(findBtn);
  await tick();
  return screen.getByLabelText('Find text') as HTMLInputElement;
}

async function typeQuery(input: HTMLInputElement, query: string): Promise<void> {
  await fireEvent.input(input, { target: { value: query } });
  await tick();
}

const CLINICAL_DOC = [
  'Synthetic note: c/o headache, s/p procedure; BP 120/80 and 120/80.',
  'Labs: Na+ 140, Na+/K+ ratio, Na baseline, H2O2 rinse, 5.0 mmol/L vs 5x0, (mg/dL).',
  'Exam: (+) Murphy, (+) rebound, (-) guarding, bare - dash, edema + and ++ and +++.',
  'Orders: q.d. dosing (not qxdx), 5*10 = 50 (not 5510 or 10), foo? check (not fo).',
  'Tokens: [PHN] [PT_NAME] path a\\b repeat {1,2} {2} anchors ^start$ choice a|b.',
  'Vitals: SpO2 >= 95% on room air.',
].join('\n\n');

describe('FindPanel clinical punctuation search (literal mode)', () => {
  it('configures SearchAndReplace with disableRegex: true', async () => {
    render(RichEditor, { value: 'Synthetic draft.' });
    await tick();
    const editor = realEditor();
    const ext = editor.extensionManager.extensions.find((e) => e.name === 'searchAndReplace');
    expect(ext).toBeDefined();
    expect((ext?.options as { disableRegex?: boolean }).disableRegex).toBe(true);
  });

  it.each([
    { query: 'Na+', expectedCount: 2, expectedTexts: ['Na+', 'Na+'] },
    { query: 'Na+/K+', expectedCount: 1, expectedTexts: ['Na+/K+'] },
    { query: '(+)', expectedCount: 2, expectedTexts: ['(+)', '(+)'] },
    { query: '(-)', expectedCount: 1, expectedTexts: ['(-)'] },
    { query: '(mg/dL)', expectedCount: 1, expectedTexts: ['(mg/dL)'] },
    { query: 'c/o', expectedCount: 1, expectedTexts: ['c/o'] },
    { query: 's/p', expectedCount: 1, expectedTexts: ['s/p'] },
    { query: '[PHN]', expectedCount: 1, expectedTexts: ['[PHN]'] },
    { query: '[PT_NAME]', expectedCount: 1, expectedTexts: ['[PT_NAME]'] },
    { query: 'q.d.', expectedCount: 1, expectedTexts: ['q.d.'] },
    { query: '5.0', expectedCount: 1, expectedTexts: ['5.0'] },
    { query: '5*10', expectedCount: 1, expectedTexts: ['5*10'] },
    { query: 'foo?', expectedCount: 1, expectedTexts: ['foo?'] },
    { query: 'a\\b', expectedCount: 1, expectedTexts: ['a\\b'] },
    { query: '{1,2}', expectedCount: 1, expectedTexts: ['{1,2}'] },
    { query: '{2}', expectedCount: 1, expectedTexts: ['{2}'] },
    { query: '^start$', expectedCount: 1, expectedTexts: ['^start$'] },
    { query: 'a|b', expectedCount: 1, expectedTexts: ['a|b'] },
    { query: '120/80', expectedCount: 2, expectedTexts: ['120/80', '120/80'] },
    { query: 'H2O2', expectedCount: 1, expectedTexts: ['H2O2'] },
    { query: 'SpO2 >= 95%', expectedCount: 1, expectedTexts: ['SpO2 >= 95%'] },
    { query: '+++', expectedCount: 1, expectedTexts: ['+++'] },
    { query: '++', expectedCount: 2, expectedTexts: ['++', '++'] },
  ])('matches "$query" literally without crashing', async ({ query, expectedCount, expectedTexts }) => {
    render(RichEditor, { value: CLINICAL_DOC });
    await tick();
    const editor = realEditor();
    const findInput = await openFindPanel();

    await typeQuery(findInput, query);

    const { results, resultIndex } = editor.storage.searchAndReplace;
    expect(results).toHaveLength(expectedCount);
    expect(resultIndex).toBe(0);
    const hits = hitElements();
    expect(hits).toHaveLength(expectedCount);
    expect(hits.map((h) => h.textContent)).toEqual(expectedTexts);
    expect(currentHitIndex()).toBe(0);
  });

  it('never crashes on standalone or mid-typing unclosed regex metacharacters', async () => {
    render(RichEditor, { value: CLINICAL_DOC });
    await tick();
    const editor = realEditor();
    const findInput = await openFindPanel();

    const hazardQueries = [
      '+',
      '++',
      '+++',
      '(',
      '(mg/dL',
      ')',
      '[',
      '[PHN',
      ']',
      '{',
      '{1,',
      '}',
      '*',
      '?',
      '\\',
      'a\\',
      '^',
      '$',
      '|',
      '.',
      '(*+?^${}()|[]\\)',
    ];

    for (const q of hazardQueries) {
      await typeQuery(findInput, q);
      expect(Array.isArray(editor.storage.searchAndReplace.results)).toBe(true);
    }

    // Also verify progressive character-by-character typing of "(mg/dL)", "[PT_NAME]", "a\\b", "{1,2}".
    for (const full of ['(mg/dL)', '[PT_NAME]', 'a\\b', '{1,2}']) {
      for (let i = 1; i <= full.length; i += 1) {
        await typeQuery(findInput, full.slice(0, i));
      }
      expect(editor.storage.searchAndReplace.results).toHaveLength(1);
    }
  });

  it('navigates next/previous across clinical punctuation matches and wraps cleanly', async () => {
    render(RichEditor, { value: 'Findings: (+) first, (+) second, (+) third; Na+ 1, Na+ 2.' });
    await tick();
    const editor = realEditor();
    const findInput = await openFindPanel();
    const nextBtn = screen.getByRole('button', { name: 'Next match' });
    const prevBtn = screen.getByRole('button', { name: 'Previous match' });

    await typeQuery(findInput, '(+)');
    expect(editor.storage.searchAndReplace.results).toHaveLength(3);
    expect(currentHitIndex()).toBe(0);

    // Next via button and Enter key, wrapping back to 0.
    await fireEvent.click(nextBtn);
    await tick();
    expect(editor.storage.searchAndReplace.resultIndex).toBe(1);
    expect(currentHitIndex()).toBe(1);

    await fireEvent.keyDown(findInput, { key: 'Enter' });
    await tick();
    expect(editor.storage.searchAndReplace.resultIndex).toBe(2);
    expect(currentHitIndex()).toBe(2);

    await fireEvent.click(nextBtn);
    await tick();
    expect(editor.storage.searchAndReplace.resultIndex).toBe(0);
    expect(currentHitIndex()).toBe(0);

    // Previous via Shift+Enter and button, wrapping from 0 to 2.
    await fireEvent.keyDown(findInput, { key: 'Enter', shiftKey: true });
    await tick();
    expect(editor.storage.searchAndReplace.resultIndex).toBe(2);
    expect(currentHitIndex()).toBe(2);

    await fireEvent.click(prevBtn);
    await tick();
    expect(editor.storage.searchAndReplace.resultIndex).toBe(1);
    expect(currentHitIndex()).toBe(1);

    // Switching to a new query resets the current index back to 0.
    await typeQuery(findInput, 'Na+');
    expect(editor.storage.searchAndReplace.results).toHaveLength(2);
    expect(editor.storage.searchAndReplace.resultIndex).toBe(0);
    expect(currentHitIndex()).toBe(0);
  });

  it('respects case sensitivity toggle on clinical abbreviations and punctuation', async () => {
    render(RichEditor, { value: 'c/o pain; C/O nausea; Na+ 140; na+ repeat.' });
    await tick();
    const editor = realEditor();
    const findInput = await openFindPanel();
    const caseCheckbox = screen.getByRole('checkbox') as HTMLInputElement;

    await typeQuery(findInput, 'c/o');
    expect(editor.storage.searchAndReplace.results).toHaveLength(2);

    await fireEvent.click(caseCheckbox);
    await tick();
    expect(editor.storage.searchAndReplace.results).toHaveLength(1);

    await typeQuery(findInput, 'Na+');
    expect(editor.storage.searchAndReplace.results).toHaveLength(1);

    await fireEvent.click(caseCheckbox);
    await tick();
    expect(editor.storage.searchAndReplace.results).toHaveLength(2);
  });

  it('replaces a targeted navigated match and preserves index while editing replace input', async () => {
    const onChange = vi.fn();
    render(RichEditor, { value: 'Exam: (+) first, (+) second, (+) third.', onChange });
    await tick();
    const editor = realEditor();
    const findInput = await openFindPanel();

    await typeQuery(findInput, '(+)');
    await fireEvent.click(screen.getByRole('button', { name: 'Next match' }));
    await tick();
    expect(editor.storage.searchAndReplace.resultIndex).toBe(1);

    // Open replace row and type replacement; resultIndex must stay on match #1.
    await fireEvent.click(screen.getByRole('button', { name: 'Toggle replace row' }));
    await tick();
    const replaceInput = screen.getByLabelText('Replace text') as HTMLInputElement;
    await fireEvent.input(replaceInput, { target: { value: '(-)' } });
    await tick();
    expect(editor.storage.searchAndReplace.resultIndex).toBe(1);

    await fireEvent.click(screen.getByRole('button', { name: 'Apply' }));
    await tick();
    expect(editor.getText()).toBe('Exam: (+) first, (-) second, (+) third.');
    expect(editor.storage.searchAndReplace.results).toHaveLength(2);
    expect(onChange).toHaveBeenCalled();
  });

  it('replaces all clinical punctuation matches literally (including $ tokens and empty replacement)', async () => {
    render(RichEditor, { value: 'Ref [PT_NAME] and [PT_NAME]; cost 5\\*10 and 5\\*10.' });
    await tick();
    const editor = realEditor();
    const findInput = await openFindPanel();

    await typeQuery(findInput, '[PT_NAME]');
    await fireEvent.click(screen.getByRole('button', { name: 'Toggle replace row' }));
    await tick();
    const replaceInput = screen.getByLabelText('Replace text') as HTMLInputElement;

    // Replacement containing regex-special "$&" and "$1" must be inserted verbatim.
    await fireEvent.input(replaceInput, { target: { value: '$1$&' } });
    await tick();
    await fireEvent.click(screen.getByRole('button', { name: 'All' }));
    await tick();
    expect(editor.getText()).toBe('Ref $1$& and $1$&; cost 5*10 and 5*10.');
    expect(editor.storage.searchAndReplace.results).toHaveLength(0);

    // Replace all with empty string removes all occurrences cleanly.
    await typeQuery(findInput, '5*10');
    expect(editor.storage.searchAndReplace.results).toHaveLength(2);
    await fireEvent.input(replaceInput, { target: { value: '' } });
    await tick();
    await fireEvent.click(screen.getByRole('button', { name: 'All' }));
    await tick();
    expect(editor.getText()).toBe('Ref $1$& and $1$&; cost  and .');
  });

  it('handles zero-match, whitespace-only, readonly mode, and panel close cleanly', async () => {
    render(RichEditor, { value: 'Labs: Na+ 140, (+) sign.', readonly: true });
    await tick();
    const editor = realEditor();
    const editorEl = document.querySelector('.rich-editor') as HTMLElement;

    // Readonly mode opens Find via Cmd/Ctrl+F and hides Replace controls.
    await fireEvent.keyDown(editorEl, { key: 'f', ctrlKey: true });
    await tick();
    const findInput = screen.getByLabelText('Find text') as HTMLInputElement;
    expect(screen.queryByRole('button', { name: 'Toggle replace row' })).toBeNull();

    // Whitespace-only and unmatched punctuation queries must not crash navigation.
    for (const q of ['   ', '[UNMATCHED]', '+++']) {
      await typeQuery(findInput, q);
      expect(editor.storage.searchAndReplace.results).toHaveLength(0);
      await fireEvent.click(screen.getByRole('button', { name: 'Next match' }));
      await fireEvent.click(screen.getByRole('button', { name: 'Previous match' }));
      await tick();
      expect(editor.storage.searchAndReplace.resultIndex).toBe(0);
    }

    // Highlight then close via Escape clears decorations and results.
    await typeQuery(findInput, '(+)');
    expect(hitElements()).toHaveLength(1);
    await fireEvent.keyDown(findInput, { key: 'Escape' });
    await tick();
    expect(screen.queryByLabelText('Find text')).toBeNull();
    expect(hitElements()).toHaveLength(0);
    expect(editor.storage.searchAndReplace.results).toHaveLength(0);
  });
});
