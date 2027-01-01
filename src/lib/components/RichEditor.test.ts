// @vitest-environment jsdom
import { cleanup, render } from '@testing-library/svelte';
import { tick } from 'svelte';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { Editor } from '@tiptap/core';
import type {} from '@sereneinserenade/tiptap-search-and-replace';
import RichEditor from './RichEditor.svelte';

vi.mock('./rich_editor/spellcheck/spellchecker', () => ({
  getSpellchecker: () => ({ load: async () => {}, check: () => true, checkWord: () => true }),
}));
afterEach(cleanup);
function realEditor() {
  return (document.querySelector('.ProseMirror') as HTMLElement & { editor: Editor }).editor;
}

describe('RichEditor programmatic editability versus content admission', () => {
  it('registers each extension once without adding link, list-keymap or trailing-node behavior', async () => {
    render(RichEditor, { value: 'Synthetic draft.' });
    await tick();
    const editor = realEditor();
    const names = editor.extensionManager.extensions.map((extension) => extension.name);
    expect(new Set(names).size).toBe(names.length);
    expect(names.filter((name) => name === 'underline')).toHaveLength(1);
    expect(names).not.toContain('link');
    expect(names).not.toContain('listKeymap');
    expect(names).not.toContain('trailingNode');
  });

  it('keeps underline formatting and undo/redo commands operational', async () => {
    render(RichEditor, { value: 'Synthetic draft.' });
    await tick();
    const editor = realEditor();
    editor.chain().setTextSelection({ from: 1, to: 10 }).toggleUnderline().run();
    expect(editor.getHTML()).toContain('<u>Synthetic</u>');
    expect(editor.commands.undo()).toBe(true);
    expect(editor.getHTML()).not.toContain('<u>');
    expect(editor.commands.redo()).toBe(true);
    expect(editor.getHTML()).toContain('<u>Synthetic</u>');
  });

  it('never reports mount, readonly toggles or external prop synchronization as user content', async () => {
    const onChange = vi.fn();
    const view = render(RichEditor, { value: 'Retained draft.', onChange });
    await tick();
    const editor = realEditor();
    expect(onChange).not.toHaveBeenCalled();
    expect(editor.isEditable).toBe(true);
    await view.rerender({ value: 'Retained draft.', readonly: true, onChange });
    expect(editor.isEditable).toBe(false);
    expect(onChange).not.toHaveBeenCalled();
    expect(editor.getText()).toBe('Retained draft.');
    await view.rerender({ value: 'External replacement.', readonly: true, onChange });
    expect(editor.getText()).toBe('External replacement.');
    await view.rerender({ value: 'External replacement.', readonly: false, onChange });
    expect(editor.isEditable).toBe(true);
    expect(onChange).not.toHaveBeenCalled();
    editor.commands.insertContentAt(editor.state.doc.content.size - 1, ' Accepted.');
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(onChange).toHaveBeenLastCalledWith('External replacement. Accepted.');
  });

  it('preserves multiline typing and formatting, find-replace and spelling content transactions', async () => {
    const onChange = vi.fn();
    render(RichEditor, { value: 'Synthetic draft.', onChange });
    await tick();
    const editor = realEditor();
    expect(onChange).not.toHaveBeenCalled();
    editor.commands.setContent('First line.\nSecond line.', { emitUpdate: true });
    expect(onChange).toHaveBeenLastCalledWith('First line.\nSecond line.');
    onChange.mockClear();
    // Actual Toolbar command, without browser-only focus geometry.
    editor.chain().setTextSelection({ from: 1, to: 6 }).toggleBold().run();
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(onChange.mock.calls[0][0]).toContain('**First**');
    onChange.mockClear();
    // Find-only metadata/selection must not admit new content.
    editor.commands.setSearchTerm('Second');
    editor.commands.setReplaceTerm('Next');
    editor.commands.nextSearchResult();
    expect(onChange).not.toHaveBeenCalled();
    editor.commands.replaceAll();
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(onChange.mock.calls[0][0]).toContain('Next line.');
    onChange.mockClear();
    // Actual spelling suggestion insertion command (no mocked editor).
    editor.chain().insertContentAt({ from: 1, to: 6 }, 'Corrected').run();
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(editor.getText()).toContain('Corrected');
  });

  it('restores explicit refusal synchronously, retains the accepted value through freeze and resumes real edits', async () => {
    let admit = true;
    const onChange = vi.fn(() => admit);
    const view = render(RichEditor, { value: 'Initial.', onChange });
    await tick();
    const editor = realEditor();
    expect(onChange).not.toHaveBeenCalled();
    editor.commands.setContent('Accepted draft.', { emitUpdate: true });
    expect(editor.getText()).toBe('Accepted draft.');
    admit = false;
    editor.commands.setContent('REFUSED before readonly render.', { emitUpdate: true });
    expect(editor.getText()).toBe('Accepted draft.');
    expect(onChange).toHaveBeenCalledTimes(2);
    await view.rerender({ value: 'Accepted draft.', readonly: true, onChange });
    onChange.mockClear();
    editor.commands.setContent('REFUSED while frozen.', { emitUpdate: true });
    expect(editor.getText()).toBe('Accepted draft.');
    expect(onChange).not.toHaveBeenCalled();
    await view.rerender({ value: 'Accepted draft.', readonly: false, onChange });
    admit = true;
    editor.commands.setContent('Accepted after resume.', { emitUpdate: true });
    expect(editor.getText()).toBe('Accepted after resume.');
    expect(onChange).toHaveBeenCalledExactlyOnceWith('Accepted after resume.');
  });

  it('skips redundant Markdown serialization when value prop echoes the last admitted edit', async () => {
    let latestValue = 'Initial draft.';
    const onChange = vi.fn((md: string) => {
      latestValue = md;
    });
    const view = render(RichEditor, { value: latestValue, onChange });
    await tick();
    const editor = realEditor();
    const mdStorage = (editor.storage as { markdown?: { getMarkdown: () => string } }).markdown!;
    const getMarkdownSpy = vi.spyOn(mdStorage, 'getMarkdown');

    // User types -> onUpdate serializes once and updates parent's value.
    editor.commands.insertContentAt(editor.state.doc.content.size - 1, ' More.');
    expect(getMarkdownSpy).toHaveBeenCalledTimes(1);

    // Parent passes the echoed value back -> sync $effect must short-circuit
    // on `value === acceptedValue` without calling getMarkdown() a second time.
    await view.rerender({ value: latestValue, onChange });
    await tick();
    expect(getMarkdownSpy).toHaveBeenCalledTimes(1);

    // Truly external value update still synchronizes content.
    await view.rerender({ value: 'External update.', onChange });
    await tick();
    expect(editor.getText()).toBe('External update.');
  });

  it('keeps SearchAndReplace in literal mode so clinical punctuation never crashes Find', async () => {
    render(RichEditor, { value: 'Labs: Na+ 140, (+) Murphy, [PT_NAME], q.d., 5*10, a\\b.' });
    await tick();
    const editor = realEditor();
    for (const term of ['+', '++', '(+)', '[PT_NAME]', 'q.d.', '5*10', 'a\\b', '(', '[']) {
      expect(() => editor.commands.setSearchTerm(term)).not.toThrow();
    }
    editor.commands.setSearchTerm('Na+');
    expect(editor.storage.searchAndReplace.results).toHaveLength(1);
  });
});
