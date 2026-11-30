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
          disableRegex: false,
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
  // recordings/tabs). Skip if the markdown round-trip matches what we already
  // have, to avoid clobbering the user's cursor mid-edit.
  $effect(() => {
    if (!editor) return;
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
    }
  });

  // React to readonly toggle.
  $effect(() => {
    if (!editor) return;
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

  /* Search & Replace highlight. The package adds the base class to every
     match and `<base>-current` to the currently-selected one. */
  :global(.rich-editor-search-hit) {
    background-color: rgba(255, 215, 0, 0.4);
  }
  :global(.rich-editor-search-hit-current) {
    background-color: rgba(255, 165, 0, 0.7);
  }

  :global(.spellcheck-misspelled) {
    text-decoration: underline wavy var(--accent, #d33);
    text-decoration-skip-ink: none;
    text-underline-offset: 2px;
  }
</style>
