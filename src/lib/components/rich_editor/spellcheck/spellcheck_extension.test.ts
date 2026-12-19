// @vitest-environment jsdom
/**
 * Tests for spellcheck_extension:
 * - P1-37: hardBreak offsets & hyphenated word checks.
 * - Pure-numeric token skipping (vitals, doses, years).
 * - Whole hyphenated token check before splitting (bundled medical & user terms).
 * - Incremental dirty-range decoration rescans (O(changed_blocks)).
 * - Targeted O(D) `requestSpellcheckRescan({ removeWord })`.
 * - Per-view debounce timer cleanup on destroy.
 * - Context menu DecorationSet fast path & readonly gating.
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
  'paragraph',
  'one',
  'two',
  'three',
  'clean',
  'text',
  'adamantiades-behcet',
]);

const mockSpell = {
  ready: true,
  load: vi.fn(async () => {}),
  check: vi.fn((w: string) => validWords.has(w.toLowerCase())),
};

vi.mock('./spellchecker', () => ({
  getSpellchecker: () => mockSpell,
}));

import {
  Spellcheck,
  wordAtPos,
  requestSpellcheckRescan,
  type SpellcheckContextMenuRequest,
} from './spellcheck_extension';

let editor: Editor | null = null;

afterEach(() => {
  editor?.destroy();
  editor = null;
  vi.useRealTimers();
  vi.clearAllMocks();
});

function createEditor(
  markdown: string,
  onContextMenu = vi.fn(),
  editable = true,
): Editor {
  const el = document.createElement('div');
  document.body.appendChild(el);
  editor = new Editor({
    element: el,
    editable,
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

    let hardBreaks = 0;
    ed.state.doc.descendants((node) => {
      if (node.type.name === 'hardBreak') hardBreaks++;
    });
    expect(hardBreaks).toBe(2);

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

  it('contextmenu uses DecorationSet fast path so valid hyphenated compounds defer to OS menu', () => {
    const onContextMenu = vi.fn<(req: SpellcheckContextMenuRequest) => void>();
    const ed = createEditor('Patient takes lisinopril-hctz\nThird wrng', onContextMenu);

    expect(mockSpell.check('lisinopril-hctz')).toBe(false);
    expect(mockSpell.check('lisinopril')).toBe(true);
    expect(mockSpell.check('hctz')).toBe(true);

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
    mockSpell.check.mockClear();

    // 1. Right-clicking valid hyphenated compound defers to OS menu with zero check() calls.
    posSpy.mockReturnValue({ pos: hyphenPos, inside: 0 });
    const evValid = new MouseEvent('contextmenu', {
      bubbles: true,
      cancelable: true,
      clientX: 10,
      clientY: 10,
    });
    ed.view.dom.dispatchEvent(evValid);
    expect(onContextMenu).not.toHaveBeenCalled();
    expect(evValid.defaultPrevented).toBe(false);
    expect(mockSpell.check).not.toHaveBeenCalled();

    // 2. Right-clicking decorated misspelled word hits DecorationSet fast path with zero check() calls.
    posSpy.mockReturnValue({ pos: badPos, inside: 0 });
    const evBad = new MouseEvent('contextmenu', {
      bubbles: true,
      cancelable: true,
      clientX: 20,
      clientY: 30,
    });
    ed.view.dom.dispatchEvent(evBad);
    expect(onContextMenu).toHaveBeenCalledTimes(1);
    expect(evBad.defaultPrevented).toBe(true);
    expect(mockSpell.check).not.toHaveBeenCalled();
    const req = onContextMenu.mock.calls[0][0];
    expect(req.word).toBe('wrng');
    expect(ed.state.doc.textBetween(req.from, req.to)).toBe('wrng');
  });
});

describe('Spellcheck performance & correctness improvements', () => {
  it('skips pure-numeric tokens without flagging or calling spell.check()', () => {
    const ed = createEditor('Patient 138/84 72 1000 2026 wrng');
    const flagged = Array.from(ed.view.dom.querySelectorAll('.spellcheck-misspelled')).map(
      (el) => el.textContent,
    );
    expect(flagged).toEqual(['wrng']);
    const checkedWords = mockSpell.check.mock.calls.map((c) => c[0]);
    expect(checkedWords).not.toContain('138');
    expect(checkedWords).not.toContain('84');
    expect(checkedWords).not.toContain('72');
    expect(checkedWords).not.toContain('1000');
    expect(checkedWords).not.toContain('2026');
  });

  it('checks whole hyphenated tokens before splitting so bundled medical hyphenated words match', () => {
    // Neither 'adamantiades' nor 'behcet' is individually in validWords,
    // only the whole hyphenated term 'adamantiades-behcet'.
    const ed = createEditor('Patient adamantiades-behcet wrng');
    const flagged = Array.from(ed.view.dom.querySelectorAll('.spellcheck-misspelled')).map(
      (el) => el.textContent,
    );
    expect(flagged).toEqual(['wrng']);
  });

  it('incrementally rescans only dirty textblocks after debounced edits', () => {
    vi.useFakeTimers();
    const ed = createEditor('Paragraph one clean\n\nParagraph two text\n\nParagraph three clean');
    mockSpell.check.mockClear();

    // Edit ONLY paragraph two by replacing "text" with "typpoo".
    let twoPos = -1;
    ed.state.doc.descendants((node, pos) => {
      if (node.isText && node.text?.includes('text')) {
        twoPos = pos + node.text.indexOf('text');
      }
    });
    expect(twoPos).toBeGreaterThan(0);

    ed.chain().insertContentAt({ from: twoPos, to: twoPos + 4 }, 'typpoo').run();
    // Debounce hasn't fired yet — zero checks on keystroke.
    expect(mockSpell.check).not.toHaveBeenCalled();

    vi.advanceTimersByTime(300);

    // Only paragraph two words were re-checked — paragraphs one and three were NOT rescanned!
    const checked = new Set(mockSpell.check.mock.calls.map((c) => c[0].toLowerCase()));
    expect(checked.has('typpoo')).toBe(true);
    expect(checked.has('two')).toBe(true);
    expect(checked.has('one')).toBe(false);
    expect(checked.has('three')).toBe(false);

    const flagged = Array.from(ed.view.dom.querySelectorAll('.spellcheck-misspelled')).map(
      (el) => el.textContent,
    );
    expect(flagged).toEqual(['typpoo']);
  });

  it('requestSpellcheckRescan({ removeWord }) strips matching decorations in O(D) without rescanning clean words', () => {
    const ed = createEditor('First wrng second otherbad third wrng');
    expect(
      Array.from(ed.view.dom.querySelectorAll('.spellcheck-misspelled')).map((el) => el.textContent),
    ).toEqual(['wrng', 'otherbad', 'wrng']);

    mockSpell.check.mockClear();
    requestSpellcheckRescan({ removeWord: 'wrng' });

    // Clean words ('first', 'second', 'third') must NOT be re-checked.
    const checked = mockSpell.check.mock.calls.map((c) => c[0].toLowerCase());
    expect(checked).not.toContain('first');
    expect(checked).not.toContain('second');
    expect(checked).not.toContain('third');

    // Both occurrences of 'wrng' cleared while 'otherbad' remains flagged.
    expect(
      Array.from(ed.view.dom.querySelectorAll('.spellcheck-misspelled')).map((el) => el.textContent),
    ).toEqual(['otherbad']);
  });

  it('clears per-view debounce timer on destroy without throwing', () => {
    vi.useFakeTimers();
    const ed = createEditor('First line');
    mockSpell.check.mockClear();

    ed.commands.insertContentAt(ed.state.doc.content.size - 1, ' typpoo');
    ed.destroy();
    editor = null;

    expect(() => vi.advanceTimersByTime(500)).not.toThrow();
    expect(mockSpell.check).not.toHaveBeenCalled();
  });

  it('suppresses spellcheck contextmenu when editor is readonly', () => {
    const onContextMenu = vi.fn<(req: SpellcheckContextMenuRequest) => void>();
    const ed = createEditor('Patient wrng', onContextMenu, false);

    let badPos = -1;
    ed.state.doc.descendants((node, pos) => {
      if (node.isText && node.text?.includes('wrng')) {
        badPos = pos + node.text.indexOf('wrng') + 1;
      }
    });
    vi.spyOn(ed.view, 'posAtCoords').mockReturnValue({ pos: badPos, inside: 0 });

    const ev = new MouseEvent('contextmenu', {
      bubbles: true,
      cancelable: true,
      clientX: 20,
      clientY: 30,
    });
    ed.view.dom.dispatchEvent(ev);
    expect(onContextMenu).not.toHaveBeenCalled();
    expect(ev.defaultPrevented).toBe(false);
  });
});
