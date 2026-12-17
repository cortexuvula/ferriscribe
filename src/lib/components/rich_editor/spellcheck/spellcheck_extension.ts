// Tiptap extension: in-app spellcheck via ProseMirror decorations.
//
// Renders an inline `.spellcheck-misspelled` decoration on every word the
// shared spellchecker singleton flags as unknown. Right-clicking a flagged
// word fires the host's `onContextMenu` callback so a custom menu can be
// shown; right-clicking a correctly-spelled word is passed through so the
// OS Cut/Copy/Paste menu still appears.
//
// PHI safety: this file performs no logging. Word content is never written
// to console or telemetry — only positions and decoration counts ever
// cross plugin boundaries.

import { Extension } from '@tiptap/core';
import { Plugin, PluginKey } from '@tiptap/pm/state';
import type { Transaction } from '@tiptap/pm/state';
import { Decoration, DecorationSet } from '@tiptap/pm/view';
import type { EditorView } from '@tiptap/pm/view';
import type { Node as ProseMirrorNode } from '@tiptap/pm/model';
import { getSpellchecker } from './spellchecker';

const SPELLCHECK_PLUGIN_KEY = new PluginKey<DecorationSet>('spellcheck');

/** Debounce timer for rescans after doc changes. Prevents per-keystroke
 *  full-document rescans which cause lag on long documents. */
const RESCAN_DEBOUNCE_MS = 250;

/** Module-level debounce state — one timer per active editor view. */
const rescanTimers = new Map<EditorView, ReturnType<typeof setTimeout>>();

/** Meta key set on transactions that should force the plugin to re-scan
 *  even when the doc did not change (e.g. after adding to user dict, after
 *  ignoring a word in-session, or after the dictionary finishes loading). */
const RESCAN_META = 'spellcheck-rescan';

export interface SpellcheckContextMenuRequest {
  word: string;
  from: number; // ProseMirror position of word start
  to: number;
  clientX: number;
  clientY: number;
}

export interface SpellcheckOptions {
  /** Called when the user right-clicks a misspelled word. The host renders
   *  the menu at the given client coordinates and calls back into the
   *  editor via the editor commands. */
  onContextMenu: (req: SpellcheckContextMenuRequest, view: EditorView) => void;
}

// Word boundary regex. \p{L} + \p{N} captures Unicode letters and numbers;
// apostrophes and hyphens are kept so contractions and hyphenated words
// stay as a single token. Stateful (`g` flag), so callers must reset
// `lastIndex` before use.
const WORD_RE = /[\p{L}\p{N}'-]+/gu;

/** Strip leading/trailing apostrophes and hyphens from a word token
 *  to avoid false positives from quotes and dashes adjacent to words. */
function cleanToken(raw: string): string {
  return raw.replace(/^['-]+|['-]+$/g, '');
}

/** Check if a word (possibly hyphenated) is correctly spelled.
 *  For hyphenated words like "lisinopril-hctz", checks each part
 *  individually — if ALL parts are correct, the whole word is correct. */
function checkWord(spell: ReturnType<typeof getSpellchecker>, word: string): boolean {
  // For hyphenated words, check each part.
  if (word.includes('-')) {
    const parts = word.split('-').filter((p) => p.length > 0);
    if (parts.length === 0) return true;
    // All parts must be correct for the compound to be correct.
    return parts.every((part) => spell.check(part));
  }
  return spell.check(word);
}

export interface WordSpan {
  text: string;
  from: number;
  to: number;
}

/**
 * Extract word tokens and their exact ProseMirror document positions from a
 * textblock node. Adjacent text nodes (e.g. different marks inside one word)
 * stay contiguous, while non-text inline leaf nodes (such as `<br>` /
 * `hardBreak`, `nodeSize >= 1`) break word boundaries and advance the doc
 * offset by `child.nodeSize`. Shared by `scanDecorations()` and `wordAtPos()`
 * so highlight positions and replacement slices always agree.
 */
function extractTextblockWords(node: ProseMirrorNode, blockStart: number): WordSpan[] {
  const runs: Array<{ text: string; positions: number[] }> = [];
  let runText = '';
  let runPositions: number[] = [];
  let docPos = blockStart;

  const flushRun = () => {
    if (runText.length > 0) {
      runs.push({ text: runText, positions: runPositions });
      runText = '';
      runPositions = [];
    }
  };

  node.forEach((child) => {
    if (child.isText && child.text) {
      runText += child.text;
      for (let i = 0; i < child.text.length; i++) {
        runPositions.push(docPos);
        docPos++;
      }
    } else {
      flushRun();
      docPos += child.nodeSize;
    }
  });
  flushRun();

  const words: WordSpan[] = [];
  for (const run of runs) {
    WORD_RE.lastIndex = 0;
    let match: RegExpExecArray | null;
    while ((match = WORD_RE.exec(run.text)) !== null) {
      const raw = match[0];
      const word = cleanToken(raw);
      if (!word) continue;
      const leadingLen = raw.length - raw.replace(/^['-]+/, '').length;
      const wordStartIdx = match.index + leadingLen;
      const wordEndIdx = wordStartIdx + word.length;
      if (wordStartIdx >= run.positions.length || wordEndIdx > run.positions.length) continue;
      const from = run.positions[wordStartIdx];
      const to = run.positions[wordEndIdx - 1] + 1;
      words.push({ text: word, from, to });
    }
  }
  return words;
}

function scanDecorations(doc: ProseMirrorNode): DecorationSet {
  const spell = getSpellchecker();
  if (!spell.ready) return DecorationSet.empty;
  const decos: Decoration[] = [];
  doc.descendants((node, pos) => {
    if (!node.isTextblock) return; // Only process textblock-level nodes
    for (const word of extractTextblockWords(node, pos + 1)) {
      if (word.text.length < 2) continue;
      if (checkWord(spell, word.text)) continue;
      decos.push(
        Decoration.inline(word.from, word.to, { class: 'spellcheck-misspelled' }),
      );
    }
  });
  return DecorationSet.create(doc, decos);
}

// Module-level dictionary-loaded flag. On load, the plugin dispatches a
// RESCAN_META transaction to EVERY active view (see addProseMirrorPlugins).
// The plugin's `apply` also checks `DICT_JUST_LOADED()` as a fallback for
// the case where the load resolved before any view was registered: the
// first transaction observed after load causes a full re-scan of that
// view. New views created after the load scan with the dictionary at
// `state.init`, so they need no signal.
let DICT_LOADED = false;
let SEEN_LOADED = false;

/** Active editor views — tracked so `requestSpellcheckRescan` can be called
 *  without a specific view reference (e.g., from the DictionaryDialog in
 *  Settings, which doesn't have access to any editor). */
const activeViews = new Set<EditorView>();
function DICT_JUST_LOADED(): boolean {
  if (DICT_LOADED && !SEEN_LOADED) {
    SEEN_LOADED = true;
    return true;
  }
  return false;
}

export function wordAtPos(
  view: EditorView,
  pos: number,
): WordSpan | null {
  const $pos = view.state.doc.resolve(pos);
  const node = $pos.parent;
  if (!node.isTextblock) return null;
  const blockStart = $pos.start();
  for (const word of extractTextblockWords(node, blockStart)) {
    if (pos >= word.from && pos <= word.to) {
      return word;
    }
  }
  return null;
}

export const Spellcheck = Extension.create<SpellcheckOptions>({
  name: 'spellcheck',

  addOptions(): SpellcheckOptions {
    return { onContextMenu: () => {} };
  },

  addProseMirrorPlugins() {
    const opts = this.options;
    // Kick off async dictionary load; on completion re-scan EVERY active
    // editor view by dispatching the rescan meta (same mechanism the
    // debounce path uses). The old one-shot signal could only ever fire
    // for the first view to run a transaction, leaving other views with
    // stale decorations until they were edited.
    const spell = getSpellchecker();
    if (!spell.ready) {
      spell.load().then(() => {
        DICT_LOADED = true;
        let dispatched = false;
        for (const v of activeViews) {
          try {
            v.dispatch(v.state.tr.setMeta(RESCAN_META, true));
            dispatched = true;
          } catch { /* view may have been destroyed */ }
        }
        // Fallback: if no view was registered yet (never in practice —
        // load is kicked off by a mounting editor), arm the one-shot so
        // the first transaction to observe the loaded dict re-scans.
        SEEN_LOADED = dispatched;
      });
    } else {
      DICT_LOADED = true;
    }

    return [
      new Plugin<DecorationSet>({
        key: SPELLCHECK_PLUGIN_KEY,
        view(editorView) {
          activeViews.add(editorView);
          return {
            destroy() {
              activeViews.delete(editorView);
            },
          };
        },
        state: {
          init: (_cfg, state) => scanDecorations(state.doc),
          apply(tr: Transaction, oldSet, _oldState, newState) {
            // Immediate rescan for non-doc-change signals (dict load, manual rescan).
            if (DICT_JUST_LOADED() || tr.getMeta(RESCAN_META)) {
              return scanDecorations(newState.doc);
            }
            if (tr.docChanged) {
              // Debounce the rescan — map existing decorations for immediate
              // position updates, then schedule a full rescan after the user
              // stops typing. This prevents O(document) scans per keystroke.
              const mapped = oldSet.map(tr.mapping, tr.doc);
              // Clear any pending debounced rescans.
              for (const t of rescanTimers.values()) clearTimeout(t);
              rescanTimers.clear();
              // Schedule a full rescan across all active views after debounce.
              const timer = setTimeout(() => {
                rescanTimers.clear();
                for (const v of activeViews) {
                  try {
                    v.dispatch(v.state.tr.setMeta(RESCAN_META, true));
                  } catch { /* view may have been destroyed */ }
                }
              }, RESCAN_DEBOUNCE_MS);
              // Track the timer for cleanup (use first active view as key).
              for (const v of activeViews) {
                rescanTimers.set(v, timer);
                break;
              }
              return mapped;
            }
            return oldSet.map(tr.mapping, tr.doc);
          },
        },
        props: {
          decorations(state) {
            return SPELLCHECK_PLUGIN_KEY.getState(state) ?? DecorationSet.empty;
          },
          handleDOMEvents: {
            contextmenu(view, event) {
              const me = event as MouseEvent;
              const pos = view.posAtCoords({
                left: me.clientX,
                top: me.clientY,
              });
              if (!pos) return false;
              const word = wordAtPos(view, pos.pos);
              if (!word || word.text.length < 2) return false;
              const spell = getSpellchecker();
              if (checkWord(spell, word.text)) return false; // spelled correctly — defer to OS menu
              opts.onContextMenu(
                {
                  word: word.text,
                  from: word.from,
                  to: word.to,
                  clientX: me.clientX,
                  clientY: me.clientY,
                },
                view,
              );
              event.preventDefault();
              return true;
            },
          },
        },
      }),
    ];
  },
});

/** Dispatch a no-op transaction tagged with the rescan meta so the
 *  spellcheck plugin re-runs `scanDecorations`. Use after mutating the
 *  user dictionary or session-ignore set from outside the editor.
 *
 *  If `view` is provided, rescans only that view. Otherwise rescans all
 *  active editor views (tracked via the plugin's `view` lifecycle hook). */
export function requestSpellcheckRescan(view?: EditorView): void {
  if (view) {
    view.dispatch(view.state.tr.setMeta(RESCAN_META, true));
  } else {
    for (const v of activeViews) {
      try {
        v.dispatch(v.state.tr.setMeta(RESCAN_META, true));
      } catch (e) {
        console.error('spellcheck rescan failed for view:', e);
      }
    }
  }
}
