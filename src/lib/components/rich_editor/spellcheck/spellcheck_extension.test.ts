// @vitest-environment jsdom
/**
 * Regression tests for P1-37:
 * - `wordAtPos()` and `scanDecorations()` must account for non-text inline
 *   leaf nodes (`<br>` / `hardBreak`, `nodeSize === 1`) and break word
 *   boundaries across them so replacement offsets never shift left and corrupt
 *   clinical notes.
 * - Right-clicking a valid hyphenated word (e.g. `lisinopril-hctz`) must use
 *   `checkWord()` rather than raw `spell.check()` so the context menu is not
 *   hijacked on words `scanDecorations()` did not flag.
 */
import { describe, it, expect, vi, afterEach } from 'vitest';
import { Editor } from '@tiptap/core';
import StarterKit from '@tiptap/starter-kit';
import { Markdown } from 'tiptap-markdown';

const validWords = new Set([
  'first',
  'line',
  'second',
  'third',
  'word',
  'lisinopril',
  'hctz',
  'patient',
  'takes',
]);

const mockSpell = {
  ready: true,
  load: vi.fn(async () => {}),
  check: vi.fn((w: string) => validWords.has(w.toLowerCase())),
};

vi.mock('./spellchecker', () => ({
  getSpellchecker: () => mockSpell,
}));

import { Spellcheck, wordAtPos, type SpellcheckContextMenuRequest } from './spellcheck_extension';

let editor: Editor | null = null;

afterEach(() => {
  editor?.destroy();
  editor = null;
  vi.clearAllMocks();
});

function createEditor(markdown: string, onContextMenu = vi.fn()): Editor {
  const el = document.createElement('div');
  document.body.appendChild(el);
  editor = new Editor({
    element: el,
    extensions: [
      StarterKit.configure({
        link: false,
        listKeymap: false,
        trailingNode: false,
      }),
      Markdown.configure({ html: false, breaks: true }),
      Spellcheck.configure({ onContextMenu }),
    ],
    content: markdown,
  });
  return editor;
}

describe('P1-37: spellcheck_extension hardBreak offsets and hyphenated words', () => {
  it('computes exact ProseMirror offsets after multiple hardBreak (<br>) nodes and replaces without corruption', () => {
    const ed = createEditor('First line\nSecond line\nThird wrng word');

    // Confirm the paragraph actually contains hardBreak nodes (breaks: true).
    let hardBreaks = 0;
    ed.state.doc.descendants((node) => {
      if (node.type.name === 'hardBreak') hardBreaks++;
    });
    expect(hardBreaks).toBe(2);

    // Find the exact doc position of "wrng" by scanning doc text.
    let targetPos = -1;
    ed.state.doc.descendants((node, pos) => {
      if (node.isText && node.text?.includes('wrng')) {
        targetPos = pos + node.text.indexOf('wrng') + 1;
      }
    });
    expect(targetPos).toBeGreaterThan(0);

    const found = wordAtPos(ed.view, targetPos);
    expect(found).not.toBeNull();
    expect(found!.text).toBe('wrng');
    expect(ed.state.doc.textBetween(found!.from, found!.to)).toBe('wrng');

    // Applying a spellcheck replacement must replace ONLY "wrng" — never shift
    // left over preceding characters or leave trailing garbage.
    ed.chain().insertContentAt({ from: found!.from, to: found!.to }, 'word').run();
    const paragraphText = ed.state.doc.textBetween(0, ed.state.doc.content.size, '\n', '\n');
    expect(paragraphText).toBe('First line\nSecond line\nThird word word');
  });

  it('breaks word boundaries across hardBreak so adjacent lines never merge into a fake misspelling', () => {
    const ed = createEditor('First\nSecond\nwrng');
    const misspelledSpans = ed.view.dom.querySelectorAll('.spellcheck-misspelled');
    const flagged = Array.from(misspelledSpans).map((el) => el.textContent);
    expect(flagged).toEqual(['wrng']);
  });

  it('contextmenu uses checkWord() so valid hyphenated compounds defer to OS menu', () => {
    const onContextMenu = vi.fn<(req: SpellcheckContextMenuRequest) => void>();
    const ed = createEditor('Patient takes lisinopril-hctz\nThird wrng', onContextMenu);

    // Raw spell.check('lisinopril-hctz') is false, while each part is valid.
    expect(mockSpell.check('lisinopril-hctz')).toBe(false);
    expect(mockSpell.check('lisinopril')).toBe(true);
    expect(mockSpell.check('hctz')).toBe(true);

    // Locate a doc pos inside 'lisinopril-hctz' and a doc pos inside 'wrng'.
    let hyphenPos = -1;
    let badPos = -1;
    ed.state.doc.descendants((node, pos) => {
      if (node.isText && node.text?.includes('lisinopril-hctz')) {
        hyphenPos = pos + node.text.indexOf('lisinopril-hctz') + 2;
      }
      if (node.isText && node.text?.includes('wrng')) {
        badPos = pos + node.text.indexOf('wrng') + 1;
      }
    });
    expect(hyphenPos).toBeGreaterThan(0);
    expect(badPos).toBeGreaterThan(0);

    const posSpy = vi.spyOn(ed.view, 'posAtCoords');

    // 1. Right-clicking valid hyphenated compound must NOT invoke onContextMenu.
    posSpy.mockReturnValue({ pos: hyphenPos, inside: 0 });
    const evValid = new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: 10, clientY: 10 });
    ed.view.dom.dispatchEvent(evValid);
    expect(onContextMenu).not.toHaveBeenCalled();
    expect(evValid.defaultPrevented).toBe(false);

    // 2. Right-clicking misspelled word after <br> MUST invoke onContextMenu with exact slice.
    posSpy.mockReturnValue({ pos: badPos, inside: 0 });
    const evBad = new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: 20, clientY: 30 });
    ed.view.dom.dispatchEvent(evBad);
    expect(onContextMenu).toHaveBeenCalledTimes(1);
    expect(evBad.defaultPrevented).toBe(true);
    const req = onContextMenu.mock.calls[0][0];
    expect(req.word).toBe('wrng');
    expect(ed.state.doc.textBetween(req.from, req.to)).toBe('wrng');
  });
});
