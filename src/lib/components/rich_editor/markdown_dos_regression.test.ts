// @vitest-environment jsdom
// src/lib/components/rich_editor/markdown_dos_regression.test.ts
// Regression coverage for the markdown-it denial-of-service advisories that reach
// this editor through tiptap-markdown (Kanban t_4d0ddb44):
//   GHSA-gfr2-rv44-r23c  unclosed multi-line link reference definition — needs no
//                        options, so it IS reachable through RichEditor.svelte
//   GHSA-r7fv-28h4-cvq7  smartquotes — only active with typographer:true
//   GHSA-vfgh-jcmw-g37q  inline HTML — only active with html:true
// tiptap-markdown constructs its parser as `markdownit({ html, linkify, breaks })`
// with no preset, so typographer defaults to false and the last two rules are off
// in the real editor. These tests drive the REAL component so that a future option
// flip (html:true, a typographer pass-through) fails here instead of silently
// reopening a quadratic path.
// Every input below is bounded synthetic ASCII (letters, quotes, brackets) — never
// clinical text. Measured through the real instance (Node 26, jsdom): the 400 KB
// reference input renders in ~110 ms on markdown-it 14.3.3 and ~4 000 ms on 14.3.1.
import { cleanup, render } from '@testing-library/svelte';
import { tick } from 'svelte';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { Editor } from '@tiptap/core';
import RichEditor from '../RichEditor.svelte';

vi.mock('./spellcheck/spellchecker', () => ({
  getSpellchecker: () => ({ load: async () => {}, check: () => true, checkWord: () => true }),
}));
afterEach(cleanup);

// Patched floor covering all three advisories (14.3.2 fixes smartquotes, 14.3.3 the
// other two). Any `markdown-it` entry below this is a reintroduced finding.
const PATCHED_FLOOR = [14, 3, 3];

interface MarkdownParser {
  md: { options: Record<string, unknown>; render(src: string): string };
}

function realEditor(): Editor {
  return (document.querySelector('.ProseMirror') as HTMLElement & { editor: Editor }).editor;
}

function realMarkdownIt(): MarkdownParser['md'] {
  return (realEditor().storage as unknown as { markdown: { parser: MarkdownParser } }).markdown.parser.md;
}

function elapsed(fn: () => void): number {
  const t0 = performance.now();
  fn();
  return performance.now() - t0;
}

// GHSA-gfr2-rv44-r23c PoC shape: a link reference definition whose title never
// closes, so the parser keeps pulling continuation lines (bytes = 9 + 2n).
function unclosedReferenceTitle(lines: number): string {
  return '[x]: y "z' + 'a\n'.repeat(lines);
}

describe('markdown-it lockfile floor (GHSA-gfr2-rv44-r23c, GHSA-r7fv-28h4-cvq7, GHSA-vfgh-jcmw-g37q)', () => {
  it('resolves every markdown-it entry in package-lock.json at or above 14.3.3', () => {
    type Lock = { packages: Record<string, { version?: string }> };
    const lock = JSON.parse(
      readFileSync(resolve(process.cwd(), 'package-lock.json'), 'utf8'),
    ) as Lock;
    const entries = Object.entries(lock.packages).filter(([path]) =>
      path.endsWith('node_modules/markdown-it'),
    );
    expect(entries.length).toBeGreaterThan(0);
    for (const [path, entry] of entries) {
      const parts = (entry.version ?? '').split('.').map(Number);
      expect(parts, `${path} has a plain semver version`).toHaveLength(3);
      for (let i = 0; i < PATCHED_FLOOR.length; i += 1) {
        if (parts[i] !== PATCHED_FLOOR[i]) {
          expect(parts[i], `${path} is ${entry.version}`).toBeGreaterThan(PATCHED_FLOOR[i]);
          break;
        }
      }
    }
  });
});

describe('RichEditor markdown-it configuration', () => {
  it('constructs the parser as RichEditor.svelte configures it: html and typographer off, breaks on', async () => {
    render(RichEditor, { value: '' });
    await tick();
    const { options } = realMarkdownIt();
    // html:false closes GHSA-vfgh-jcmw-g37q; typographer:false (tiptap-markdown never
    // passes it) closes GHSA-r7fv-28h4-cvq7.
    expect(options.html).toBe(false);
    expect(options.typographer).toBe(false);
    expect(options.linkify).toBe(false);
    expect(options.breaks).toBe(true);
  });
});

describe('GHSA-gfr2-rv44-r23c: unclosed multi-line link reference definition through the real editor', () => {
  it('renders a 400 KB unclosed title in bounded time on the real parser instance', async () => {
    render(RichEditor, { value: 'Synthetic draft.' });
    await tick();
    const input = unclosedReferenceTitle(200_000); // 400 009 bytes
    expect(input).toHaveLength(400_009);
    // `md.render(content)` is exactly the call tiptap-markdown's parse() makes before
    // any DOM work. 14.3.1: ~4 000 ms here (quadratic in the continuation-line count).
    // 14.3.3: ~110 ms. The bound is ~18x the fixed cost and ~half the vulnerable cost;
    // the generous test timeout lets a vulnerable build fail on this assertion rather
    // than on a generic timeout.
    const renderMs = elapsed(() => realMarkdownIt().render(input));
    expect(renderMs).toBeLessThan(2_000);
  }, 20_000);

  it('admits the PoC shape through the setContent call site and keeps the editor usable', async () => {
    render(RichEditor, { value: 'Synthetic draft.' });
    await tick();
    const editor = realEditor();
    // Same call as RichEditor.svelte's external-value effect: setContent(value, { emitUpdate: false }).
    editor.commands.setContent(unclosedReferenceTitle(2_000), { emitUpdate: false });
    // An unclosed definition is NOT a link reference definition: it stays literal text.
    expect(editor.getText().startsWith('[x]: y "za')).toBe(true);
    editor.commands.setContent('After the pathological input.', { emitUpdate: false });
    expect(editor.getText()).toBe('After the pathological input.');
  });

  it('keeps ordinary reference-definition semantics and enforces the CommonMark 999-code-point label limit', async () => {
    render(RichEditor, { value: '' });
    await tick();
    const renderMd = realMarkdownIt().render.bind(realMarkdownIt());
    // Unclosed title / label: literal paragraphs (tiptap-markdown's patched renderer
    // emits `<br>` without a newline and no trailing newline). Identical on 14.3.1.
    expect(renderMd('[x]: y "z\na\n')).toBe('<p>[x]: y &quot;z<br>a</p>');
    expect(renderMd('[x\na\n')).toBe('<p>[x<br>a</p>');
    // Valid definitions, including multi-line titles and labels, still become links.
    expect(renderMd('[x]: y "z"\n\n[x]\n')).toBe('<p><a href="y" title="z">x</a></p>');
    expect(renderMd('[x]: y "z\n  w"\n\n[x]\n')).toBe('<p><a href="y" title="z\nw">x</a></p>');
    expect(renderMd('[x\n  y]: z\n\n[x y]\n')).toBe('<p><a href="z">x y</a></p>');
    // The one deliberate semantic change in 14.3.3: labels longer than CommonMark's
    // 999-code-point limit are no longer definitions (14.3.1 rendered this as a link).
    const longLabel = `[${'a'.repeat(1_000)}]: z\n\n[${'a'.repeat(1_000)}]\n`;
    expect(renderMd(longLabel)).not.toContain('<a ');
  });
});

describe('GHSA-r7fv-28h4-cvq7 and GHSA-vfgh-jcmw-g37q under the editor configuration', () => {
  it('renders the smartquotes and inline-HTML PoCs as plain paragraphs in bounded time', async () => {
    render(RichEditor, { value: '' });
    await tick();
    const md = realMarkdownIt();
    const renderMd = md.render.bind(md);
    // Advisory PoCs. With typographer:false / html:false these are plain paragraphs.
    const smartquotes = '"a '.repeat(16_000) + "b' ".repeat(16_000); // 96 000 bytes
    const htmlInline = 'x ' + '<!--'.repeat(32_000); // 128 002 bytes
    expect(renderMd(smartquotes)).toContain('<p>&quot;a ');
    expect(renderMd(htmlInline)).toContain('<p>x &lt;!--');
    // 14.3.1 under the advisory options (typographer:true / html:true) took ~440 ms and
    // ~3 800 ms on these inputs; under the editor's options both are linear on either
    // version. The bound guards the configuration, not the markdown-it version.
    expect(elapsed(() => renderMd(smartquotes))).toBeLessThan(500);
    expect(elapsed(() => renderMd(htmlInline))).toBeLessThan(500);
  });
});
