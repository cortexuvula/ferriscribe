<script lang="ts">
  import { onMount, onDestroy } from 'svelte';
  import { Editor } from '@tiptap/core';
  import StarterKit from '@tiptap/starter-kit';
  import Underline from '@tiptap/extension-underline';
  import { Markdown } from 'tiptap-markdown';
  import { SearchAndReplace } from '@sereneinserenade/tiptap-search-and-replace';
  import Toolbar from './rich_editor/Toolbar.svelte';
  import FindPanel from './rich_editor/FindPanel.svelte';
  import { Spellcheck, type SpellcheckContextMenuRequest } from './rich_editor/spellcheck/spellcheck_extension';
  import SpellcheckMenu from './rich_editor/spellcheck/SpellcheckMenu.svelte';

  interface Props {
    value?: string;
    placeholder?: string;
    readonly?: boolean;
    onChange?: (v: string) => boolean | void;
  }

  const { value = '', placeholder = '', readonly = false, onChange = () => {} }: Props = $props();

  let editorEl: HTMLDivElement;
  // Last synchronously admitted markdown, independent of prop/render timing.
  let acceptedValue = '';
  // `editor` is $state so the reassignment in onMount flows to child components
  // (Toolbar) that consume it as a reactive prop.
  let editor = $state<Editor | null>(null);
  let findOpen = $state(false);
  let spellcheckRequest = $state<SpellcheckContextMenuRequest | null>(null);

  // Hoisted so onDestroy can detach the same handler instance.
  const onKeyDown = (e: KeyboardEvent) => {
    const metaOrCtrl = e.metaKey || e.ctrlKey;
    if (!metaOrCtrl) return;
    const key = e.key.toLowerCase();
    if (key === 'f' || key === 'h') {
      e.preventDefault();
      findOpen = true;
    }
  };

  onMount(() => {
    acceptedValue = value;
    editor = new Editor({
      element: editorEl,
      extensions: [
        // Keep the v2 feature set: Underline remains explicit; the new v3 link,
        // list-keymap and trailing-paragraph behaviors are not part of this migration.
        StarterKit.configure({ underline: false, link: false, listKeymap: false, trailingNode: false }),
        Underline,
        Markdown.configure({ html: false, breaks: true }),
        SearchAndReplace.configure({
          searchResultClass: 'rich-editor-search-hit',
          // Literal search only: clinical notes routinely contain regex
          // metacharacters (e.g. +, ++, (+), (-), [PHN], q.d., 5*10, a\b).
          // Leaving disableRegex: false passes raw input to new RegExp(..., 'gui'),
          // throwing SyntaxError inside ProseMirror's plugin apply().
          disableRegex: true,
        }),
        Spellcheck.configure({
          onContextMenu: (req) => {
            spellcheckRequest = req;
          },
        }),
      ],
      editable: !readonly,
      content: value,
      editorProps: {
        attributes: {
          class: 'rich-editor-area',
          spellcheck: 'false',
        },
      },
      onUpdate: ({ editor }) => {
        // Read Markdown out via the Markdown extension storage.
        // Strip tiptap-markdown's hard-break escapes: it emits `\` before
        // single newlines when breaks:true. Only strip when preceded by a
        // non-whitespace character (the tiptap pattern) — a literal trailing
        // backslash in a Windows path or formula at a line boundary would
        // have whitespace or nothing before it.
        const raw = (editor.storage as { markdown?: { getMarkdown: () => string } })
          .markdown?.getMarkdown() ?? editor.getText();
        const md = raw.replace(/(?<=\S)\\\n/g, '\n');
        // Restore synchronously on explicit refusal (including programmatic
        // toolbar/find/spelling transactions that raced the readonly effect).
        if (readonly || onChange(md) === false) editor.commands.setContent(acceptedValue, { emitUpdate: false });
        else acceptedValue = md;
      },
    });
    editorEl.addEventListener('keydown', onKeyDown);
  });

  onDestroy(() => {
    editorEl?.removeEventListener('keydown', onKeyDown);
    editor?.destroy();
    editor = null;
  });

  // Update content when the value prop changes from outside (e.g. switching
  // recordings/tabs). Skip if the value matches what we already admitted via
  // onUpdate (eliminates a redundant full-document Markdown serialization on
  // every keystroke), or if the markdown round-trip matches the current doc.
  $effect(() => {
    if (!editor) return;
    if (value === acceptedValue) return;
    const raw = (editor.storage as { markdown?: { getMarkdown: () => string } })
      .markdown?.getMarkdown() ?? '';
    // Apply the same hard-break-escape strip onUpdate applies before
    // reporting (see above): `value` arrives stripped, `raw` still carries
    // tiptap-markdown's `\` escapes. Without this, any document containing
    // a hard break never compares equal and every keystroke round-trips
    // into setContent — resetting the cursor mid-typing.
    const current = raw.replace(/(?<=\S)\\\n/g, '\n');
    if (value !== current) {
      acceptedValue = value;
      editor.commands.setContent(value, { emitUpdate: false });
    } else {
      acceptedValue = value;
    }
  });

  // React to readonly toggle.
  $effect(() => {
    if (!editor) return;
    if (readonly && spellcheckRequest) {
      spellcheckRequest = null;
    }
    // Tiptap emits a synthetic update by default, even without a document
    // change. Editability is not user input: do not re-enter onChange (or
    // capture its parent-store reads in this effect). Content transactions,
    // including toolbar/find/spelling edits, still use the normal onUpdate.
    editor.setEditable(!readonly, false);
  });
</script>

<div class="rich-editor-wrapper">
  {#if !readonly}
    <Toolbar {editor} onFindClick={() => (findOpen = true)} />
  {/if}
  <div class="rich-editor-host">
    <FindPanel
      {editor}
      open={findOpen}
      {readonly}
      onClose={() => (findOpen = false)}
    />
    <div class="rich-editor" bind:this={editorEl} aria-label={placeholder || 'Editor'}></div>
    <SpellcheckMenu
      {editor}
      request={spellcheckRequest}
      onClose={() => (spellcheckRequest = null)}
    />
  </div>
</div>

<style>
  .rich-editor-wrapper {
    flex: 1;
    display: flex;
    flex-direction: column;
    overflow: hidden;
    min-height: 0;
  }

  .rich-editor-host {
    position: relative;
    flex: 1;
    display: flex;
    flex-direction: column;
    overflow: hidden;
    min-height: 0;
  }

  .rich-editor {
    flex: 1;
    display: flex;
    flex-direction: column;
    overflow: hidden;
    min-height: 0;
  }

  :global(.rich-editor-area) {
    flex: 1;
    width: 100%;
    height: 100%;
    padding: 16px;
    font-size: 14px;
    line-height: 1.6;
    background-color: var(--bg-primary);
    color: var(--text-primary);
    outline: none;
    overflow-y: auto;
  }

  :global(.rich-editor-area p) { margin: 0 0 0.5em 0; }
  :global(.rich-editor-area p:last-child) { margin-bottom: 0; }
  :global(.rich-editor-area ul),
  :global(.rich-editor-area ol) { margin: 0 0 0.5em 1.5em; }

  :global(.rich-editor-area h1) {
    font-size: 1.5em;
    font-weight: 700;
    line-height: 1.3;
    margin: 0.9em 0 0.45em 0;
    color: var(--text-primary);
  }
  :global(.rich-editor-area h2) {
    font-size: 1.25em;
    font-weight: 600;
    line-height: 1.35;
    margin: 0.8em 0 0.4em 0;
    color: var(--text-primary);
  }
  :global(.rich-editor-area h3) {
    font-size: 1.1em;
    font-weight: 600;
    line-height: 1.4;
    margin: 0.7em 0 0.35em 0;
    color: var(--text-primary);
  }
  :global(.rich-editor-area h1:first-child),
  :global(.rich-editor-area h2:first-child),
  :global(.rich-editor-area h3:first-child) {
    margin-top: 0;
  }
  :global(.rich-editor-area blockquote) {
    margin: 0.6em 0;
    padding: 8px 12px;
    border-left: 3px solid var(--accent);
    background-color: var(--bg-secondary);
    color: var(--text-secondary);
    border-radius: 0 var(--radius-sm) var(--radius-sm) 0;
  }
  :global(.rich-editor-area hr) {
    border: none;
    border-top: 1px solid var(--border);
    margin: 1em 0;
  }
  :global(.rich-editor-area ::selection) {
    background-color: color-mix(in srgb, var(--accent) 30%, transparent);
    color: var(--text-primary);
  }

  /* Search & Replace highlight. The package adds the base class to every
     match and `<base>-current` to the currently-selected one. */
  :global(.rich-editor-search-hit) {
    background-color: #fff3bf;
    color: #1a1b1e;
    border-radius: 2px;
  }
  :global([data-theme='dark'] .rich-editor-search-hit) {
    background-color: rgba(255, 212, 59, 0.25);
    color: #f8f9fa;
  }
  :global(.rich-editor-search-hit-current) {
    background-color: #ffb703;
    color: #1a1b1e;
    border-radius: 2px;
  }

  :global(.spellcheck-misspelled) {
    text-decoration: underline wavy var(--danger);
    text-decoration-skip-ink: none;
    text-underline-offset: 2px;
  }
</style>
