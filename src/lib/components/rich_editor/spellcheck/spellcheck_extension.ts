// Tiptap extension: in-app spellcheck via ProseMirror decorations.
//
// Renders an inline `.spellcheck-misspelled` decoration on every word the
// shared spellchecker singleton flags as unknown. Right-clicking a flagged
// word fires the host's `onContextMenu` callback so a custom menu can be
// shown; right-clicking a correctly-spelled word is passed through so the
// OS Cut/Copy/Paste menu still appears.
//
// Performance design:
// - Incremental dirty-range scanning: edits track changed ranges from `tr.steps`
//   and rescan ONLY affected textblocks after a per-view 250 ms debounce,
//   replacing decorations in O(changed_blocks) instead of O(document).
// - O(1)-space tokenizer: contiguous text runs track `{ text, startPos }` rather
//   than allocating a per-character `number[]` array, and strip leading/trailing
//   apostrophes/hyphens with `charCodeAt` instead of inner-loop regex `.replace`.
// - Targeted O(D) removal via `requestSpellcheckRescan({ removeWord })` when
//   adding or ignoring a single word.
// - Per-view debounce timers live in `Plugin.view()` and are cleared in
//   `destroy()` (no module-level timer map leaking destroyed EditorViews).
//
// PHI safety: word content is never written to console or telemetry — only
// sanitized error codes, positions, and decoration counts ever cross boundaries.

import { Extension } from '@tiptap/core';
import { Plugin, PluginKey } from '@tiptap/pm/state';
import type { Transaction } from '@tiptap/pm/state';
import { Decoration, DecorationSet } from '@tiptap/pm/view';
import type { EditorView } from '@tiptap/pm/view';
import type { Node as ProseMirrorNode } from '@tiptap/pm/model';
import { getSpellchecker, type Spellchecker } from './spellchecker';
import { HAS_LETTER_RE } from './spellcheck_core';
import { sanitizedErr } from '../../../utils/sanitizedErr';

interface DocRange {
  from: number;
  to: number;
}

interface SpellcheckPluginState {
  decorations: DecorationSet;
  /** Dirty document ranges accumulated since the last debounced scan, always
   *  mapped into the current document's coordinate space. */
  dirtyRanges: DocRange[];
}

const SPELLCHECK_PLUGIN_KEY = new PluginKey<SpellcheckPluginState>('spellcheck');

/** Debounce timer for incremental rescans after doc changes. */
const RESCAN_DEBOUNCE_MS = 250;

/** Meta key: force a full-document rescan (dict load, medical toggle, bulk sync). */
export const RESCAN_META = 'spellcheck-rescan';

/** Meta key: incrementally rescan only accumulated dirty textblocks. */
const SCAN_DIRTY_META = 'spellcheck-scan-dirty';

/** Meta key: strip decorations matching a single newly-accepted word in O(D). */
const REMOVE_WORD_META = 'spellcheck-remove-word';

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

export interface SpellcheckRescanOptions {
  view?: EditorView;
  /** When set, removes existing misspelled decorations matching this word in
   *  O(D) instead of rescanning the entire document. */
  removeWord?: string;
}

// Word boundary regex. \p{L} + \p{N} captures Unicode letters and numbers;
// apostrophes and hyphens are kept so contractions and hyphenated words
// stay as a single token. Stateful (`g` flag), so callers must reset
// `lastIndex` before use.
const WORD_RE = /[\p{L}\p{N}'-]+/gu;

/** Check if a word (possibly hyphenated) is correctly spelled.
 *  Skips tokens with no letters (pure numbers such as vitals, doses, years).
 *  Checks the whole token BEFORE splitting on `-` so bundled hyphenated
 *  medical terms (4,969 entries) and user-added hyphenated words match
 *  directly, falling back to part-by-part validation otherwise. */
export function checkWord(spell: Pick<Spellchecker, 'check'>, word: string): boolean {
  if (!HAS_LETTER_RE.test(word)) return true;
  if (spell.check(word)) return true;
  if (word.includes('-')) {
    const parts = word.split('-').filter((p) => p.length > 0);
    if (parts.length === 0) return true;
    return parts.every((part) => !HAS_LETTER_RE.test(part) || spell.check(part));
  }
  return false;
}

export interface WordSpan {
  text: string;
  from: number;
  to: number;
}

/**
 * Extract word tokens and their exact ProseMirror document positions from a
 * textblock node. Adjacent text nodes (e.g. different marks inside one word)
 * stay contiguous at `runStartPos + offset` (O(1) space per run), while
 * non-text inline leaf nodes (such as `<br>` / `hardBreak`, `nodeSize >= 1`)
 * break word boundaries and advance the doc offset by `child.nodeSize`.
 * Shared by scanning and `wordAtPos()` so highlight positions and replacement
 * slices always agree.
 */
function extractTextblockWords(node: ProseMirrorNode, blockStart: number): WordSpan[] {
  const runs: Array<{ text: string; startPos: number }> = [];
  let runText = '';
  let runStartPos = blockStart;
  let docPos = blockStart;

  const flushRun = () => {
    if (runText.length > 0) {
      runs.push({ text: runText, startPos: runStartPos });
      runText = '';
    }
  };

  node.forEach((child) => {
    if (child.isText && child.text) {
      if (runText.length === 0) runStartPos = docPos;
      runText += child.text;
      docPos += child.text.length;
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
      // Trim leading/trailing apostrophes (39) and hyphens (45) without
      // intermediate regex allocations.
      let s = 0;
      let e = raw.length;
      while (s < e) {
        const c = raw.charCodeAt(s);
        if (c === 39 || c === 45) s++;
        else break;
      }
      while (e > s) {
        const c = raw.charCodeAt(e - 1);
        if (c === 39 || c === 45) e--;
        else break;
      }
      if (e <= s) continue;
      const word = s === 0 && e === raw.length ? raw : raw.slice(s, e);
      const from = run.startPos + match.index + s;
      const to = run.startPos + match.index + e;
      words.push({ text: word, from, to });
    }
  }
  return words;
}

function collectTextblockDecorations(
  node: ProseMirrorNode,
  blockStart: number,
  spell: ReturnType<typeof getSpellchecker>,
  out: Decoration[],
): void {
  for (const word of extractTextblockWords(node, blockStart)) {
    if (word.text.length < 2) continue;
    if (!HAS_LETTER_RE.test(word.text)) continue;
    if (checkWord(spell, word.text)) continue;
    out.push(
      Decoration.inline(word.from, word.to, { class: 'spellcheck-misspelled' }),
    );
  }
}

function scanDecorations(doc: ProseMirrorNode): DecorationSet {
  const spell = getSpellchecker();
  if (!spell.ready) return DecorationSet.empty;
  const decos: Decoration[] = [];
  doc.descendants((node, pos) => {
    if (!node.isTextblock) return;
    collectTextblockDecorations(node, pos + 1, spell, decos);
    return false;
  });
  return DecorationSet.create(doc, decos);
}

function mergeRanges(ranges: DocRange[]): DocRange[] {
  if (ranges.length <= 1) return ranges;
  const sorted = ranges.slice().sort((a, b) => a.from - b.from || a.to - b.to);
  const merged: DocRange[] = [{ from: sorted[0].from, to: sorted[0].to }];
  for (let i = 1; i < sorted.length; i++) {
    const last = merged[merged.length - 1];
    const cur = sorted[i];
    if (cur.from <= last.to) {
      if (cur.to > last.to) last.to = cur.to;
    } else {
      merged.push({ from: cur.from, to: cur.to });
    }
  }
  return merged;
}

function expandRangeToTextblocks(doc: ProseMirrorNode, range: DocRange): DocRange {
  const maxPos = doc.content.size;
  const clampedFrom = Math.max(0, Math.min(range.from, maxPos));
  const clampedTo = Math.max(clampedFrom, Math.min(range.to, maxPos));
  let scanFrom = clampedFrom;
  let scanTo = clampedTo;

  const $from = doc.resolve(clampedFrom);
  for (let d = $from.depth; d > 0; d--) {
    if ($from.node(d).isTextblock) {
      scanFrom = Math.min(scanFrom, $from.before(d));
      scanTo = Math.max(scanTo, $from.after(d));
      break;
    }
  }
  const $to = doc.resolve(clampedTo);
  for (let d = $to.depth; d > 0; d--) {
    if ($to.node(d).isTextblock) {
      scanFrom = Math.min(scanFrom, $to.before(d));
      scanTo = Math.max(scanTo, $to.after(d));
      break;
    }
  }
  return { from: scanFrom, to: scanTo };
}

function scanDirtyRanges(
  doc: ProseMirrorNode,
  currentSet: DecorationSet,
  dirtyRanges: DocRange[],
): DecorationSet {
  const spell = getSpellchecker();
  if (!spell.ready) return DecorationSet.empty;
  if (dirtyRanges.length === 0) return currentSet;

  const expanded = mergeRanges(dirtyRanges.map((r) => expandRangeToTextblocks(doc, r)));
  const visitedBlocks = new Set<number>();
  const toRemove: Decoration[] = [];
  const toAdd: Decoration[] = [];

  for (const range of expanded) {
    doc.nodesBetween(range.from, range.to, (node, pos) => {
      if (!node.isTextblock) return;
      if (visitedBlocks.has(pos)) return false;
      visitedBlocks.add(pos);

      const blockStart = pos + 1;
      const blockEnd = pos + node.nodeSize - 1;
      const existing = currentSet.find(blockStart, blockEnd);
      for (let i = 0; i < existing.length; i++) {
        toRemove.push(existing[i]);
      }
      collectTextblockDecorations(node, blockStart, spell, toAdd);
      return false;
    });
  }

  let nextSet = toRemove.length > 0 ? currentSet.remove(toRemove) : currentSet;
  if (toAdd.length > 0) {
    nextSet = nextSet.add(doc, toAdd);
  }
  return nextSet;
}

function removeWordDecorations(
  doc: ProseMirrorNode,
  decos: DecorationSet,
  removedWord: string,
): DecorationSet {
  const spell = getSpellchecker();
  const targetLower = removedWord.toLowerCase();
  const all = decos.find();
  if (all.length === 0) return decos;

  const toRemove: Decoration[] = [];
  for (let i = 0; i < all.length; i++) {
    const d = all[i];
    const text = doc.textBetween(d.from, d.to);
    const lower = text.toLowerCase();
    if (lower === targetLower || (lower.includes(targetLower) && checkWord(spell, text))) {
      toRemove.push(d);
    }
  }
  return toRemove.length > 0 ? decos.remove(toRemove) : decos;
}

function collectDocWords(doc: ProseMirrorNode): string[] {
  const words: string[] = [];
  doc.descendants((node, pos) => {
    if (!node.isTextblock) return;
    for (const w of extractTextblockWords(node, pos + 1)) {
      if (w.text.length >= 2 && HAS_LETTER_RE.test(w.text)) {
        words.push(w.text);
      }
    }
    return false;
  });
  return words;
}

function collectRangeWords(doc: ProseMirrorNode, dirtyRanges: DocRange[]): string[] {
  const expanded = mergeRanges(dirtyRanges.map((r) => expandRangeToTextblocks(doc, r)));
  const visitedBlocks = new Set<number>();
  const words: string[] = [];
  for (const range of expanded) {
    doc.nodesBetween(range.from, range.to, (node, pos) => {
      if (!node.isTextblock) return;
      if (visitedBlocks.has(pos)) return false;
      visitedBlocks.add(pos);
      for (const w of extractTextblockWords(node, pos + 1)) {
        if (w.text.length >= 2 && HAS_LETTER_RE.test(w.text)) {
          words.push(w.text);
        }
      }
      return false;
    });
  }
  return words;
}

function extractDirtyRangesFromTr(tr: Transaction, prevDirty: DocRange[]): DocRange[] {
  const docSize = tr.doc.content.size;
  const next: DocRange[] = [];

  for (let i = 0; i < prevDirty.length; i++) {
    const r = prevDirty[i];
    const from = Math.max(0, Math.min(tr.mapping.map(r.from, -1), docSize));
    const to = Math.max(from, Math.min(tr.mapping.map(r.to, 1), docSize));
    next.push({ from, to });
  }

  for (let i = 0; i < tr.steps.length; i++) {
    const stepMap = tr.mapping.maps[i];
    const restMapping = tr.mapping.slice(i + 1);
    stepMap.forEach((_oldStart, _oldEnd, newStart, newEnd) => {
      const from = Math.max(0, Math.min(restMapping.map(newStart, -1), docSize));
      const to = Math.max(from, Math.min(restMapping.map(newEnd, 1), docSize));
      next.push({ from, to });
    });
  }

  return mergeRanges(next);
}

function posInDirtyTextblock(doc: ProseMirrorNode, pos: number, ranges: DocRange[]): boolean {
  for (let i = 0; i < ranges.length; i++) {
    const expanded = expandRangeToTextblocks(doc, ranges[i]);
    if (pos >= expanded.from && pos <= expanded.to) return true;
  }
  return false;
}

/** Active editor views and their per-view full-rescan triggers, tracked so
 *  `requestSpellcheckRescan` can be called without a specific view reference
 *  (e.g., from DictionaryDialog or Settings). */
const activeViews = new Set<EditorView>();
const viewFullScanners = new Map<EditorView, () => void>();

export function wordAtPos(view: EditorView, pos: number): WordSpan | null {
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

    return [
      new Plugin<SpellcheckPluginState>({
        key: SPELLCHECK_PLUGIN_KEY,
        view(editorView) {
          activeViews.add(editorView);
          let debounceTimer: ReturnType<typeof setTimeout> | null = null;
          let destroyed = false;
          let scanSeq = 0;

          const runFullScan = () => {
            if (destroyed) return;
            const currentSpell = getSpellchecker();
            if (!currentSpell.ready) return;
            if (currentSpell.usesWorker && typeof currentSpell.primeWords === 'function') {
              const seq = ++scanSeq;
              const words = collectDocWords(editorView.state.doc);
              void currentSpell.primeWords(words).then(() => {
                if (destroyed || seq !== scanSeq) return;
                try {
                  editorView.dispatch(editorView.state.tr.setMeta(RESCAN_META, true));
                } catch {
                  /* view may have been destroyed */
                }
              });
            } else {
              try {
                editorView.dispatch(editorView.state.tr.setMeta(RESCAN_META, true));
              } catch {
                /* view may have been destroyed */
              }
            }
          };

          const runDirtyScan = () => {
            if (destroyed) return;
            const currentSpell = getSpellchecker();
            if (!currentSpell.ready) return;
            const pluginState = SPELLCHECK_PLUGIN_KEY.getState(editorView.state);
            if (!pluginState || pluginState.dirtyRanges.length === 0) return;

            if (currentSpell.usesWorker && typeof currentSpell.primeWords === 'function') {
              const seq = scanSeq;
              const words = collectRangeWords(editorView.state.doc, pluginState.dirtyRanges);
              void currentSpell.primeWords(words).then(() => {
                if (destroyed || seq !== scanSeq) return;
                try {
                  editorView.dispatch(editorView.state.tr.setMeta(SCAN_DIRTY_META, true));
                } catch {
                  /* view may have been destroyed */
                }
              });
            } else {
              try {
                editorView.dispatch(editorView.state.tr.setMeta(SCAN_DIRTY_META, true));
              } catch {
                /* view may have been destroyed */
              }
            }
          };

          viewFullScanners.set(editorView, runFullScan);

          const spell = getSpellchecker();
          if (!spell.ready) {
            spell
              .load()
              .then(() => {
                runFullScan();
              })
              .catch((err) => {
                console.error('Spellcheck dictionary failed to load:', sanitizedErr(err));
              });
          } else if (spell.usesWorker) {
            // Worker is already initialized: prime words for this newly mounted
            // view asynchronously without blocking mount.
            runFullScan();
          }

          const unsubDictChange = spell.onDictionaryChange?.(() => {
            runFullScan();
          });

          return {
            update(view, prevState) {
              if (destroyed) return;
              if (view.state.doc === prevState.doc) return;
              scanSeq++;
              if (debounceTimer !== null) clearTimeout(debounceTimer);
              debounceTimer = setTimeout(() => {
                debounceTimer = null;
                runDirtyScan();
              }, RESCAN_DEBOUNCE_MS);
            },
            destroy() {
              destroyed = true;
              if (debounceTimer !== null) {
                clearTimeout(debounceTimer);
                debounceTimer = null;
              }
              unsubDictChange?.();
              viewFullScanners.delete(editorView);
              activeViews.delete(editorView);
            },
          };
        },
        state: {
          init: (_cfg, state): SpellcheckPluginState => ({
            decorations: scanDecorations(state.doc),
            dirtyRanges: [],
          }),
          apply(tr: Transaction, prev, _oldState, newState): SpellcheckPluginState {
            if (tr.getMeta(RESCAN_META)) {
              return {
                decorations: scanDecorations(newState.doc),
                dirtyRanges: [],
              };
            }

            const removedWord = tr.getMeta(REMOVE_WORD_META) as string | undefined;
            if (typeof removedWord === 'string' && removedWord.length > 0) {
              const mapped = tr.docChanged
                ? prev.decorations.map(tr.mapping, tr.doc)
                : prev.decorations;
              const dirtyRanges = tr.docChanged
                ? extractDirtyRangesFromTr(tr, prev.dirtyRanges)
                : prev.dirtyRanges;
              return {
                decorations: removeWordDecorations(newState.doc, mapped, removedWord),
                dirtyRanges,
              };
            }

            if (tr.getMeta(SCAN_DIRTY_META)) {
              const mapped = tr.docChanged
                ? prev.decorations.map(tr.mapping, tr.doc)
                : prev.decorations;
              const dirtyRanges = tr.docChanged
                ? extractDirtyRangesFromTr(tr, prev.dirtyRanges)
                : prev.dirtyRanges;
              return {
                decorations: scanDirtyRanges(newState.doc, mapped, dirtyRanges),
                dirtyRanges: [],
              };
            }

            if (tr.docChanged) {
              // Map existing decorations immediately; Plugin.view().update()
              // schedules the per-view debounced incremental scan of dirtyRanges.
              return {
                decorations: prev.decorations.map(tr.mapping, tr.doc),
                dirtyRanges: extractDirtyRangesFromTr(tr, prev.dirtyRanges),
              };
            }

            return prev;
          },
        },
        props: {
          decorations(state) {
            return SPELLCHECK_PLUGIN_KEY.getState(state)?.decorations ?? DecorationSet.empty;
          },
          handleDOMEvents: {
            contextmenu(view, event) {
              // Never open edit-suggestion menus on readonly editors.
              if (!view.editable) return false;

              const me = event as MouseEvent;
              const pos = view.posAtCoords({
                left: me.clientX,
                top: me.clientY,
              });
              if (!pos) return false;

              const pluginState = SPELLCHECK_PLUGIN_KEY.getState(view.state);
              const dirty = pluginState?.dirtyRanges ?? [];
              const inDirty =
                dirty.length > 0 && posInDirtyTextblock(view.state.doc, pos.pos, dirty);

              // Fast path: query existing DecorationSet in O(log D) with zero
              // paragraph re-tokenization or spellcheck calls when not in a
              // pending debounce dirty range.
              if (pluginState && !inDirty) {
                const hits = pluginState.decorations.find(pos.pos, pos.pos);
                if (hits.length === 0) return false;
                const d = hits[0];
                const text = view.state.doc.textBetween(d.from, d.to);
                if (text.length < 2 || !HAS_LETTER_RE.test(text)) return false;
                opts.onContextMenu(
                  {
                    word: text,
                    from: d.from,
                    to: d.to,
                    clientX: me.clientX,
                    clientY: me.clientY,
                  },
                  view,
                );
                event.preventDefault();
                return true;
              }

              // Fallback while a debounced edit scan is still pending at `pos`.
              const word = wordAtPos(view, pos.pos);
              if (!word || word.text.length < 2 || !HAS_LETTER_RE.test(word.text)) return false;
              const spell = getSpellchecker();
              if (checkWord(spell, word.text)) return false;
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

function isEditorView(value: unknown): value is EditorView {
  return (
    typeof value === 'object' &&
    value !== null &&
    'dispatch' in value &&
    typeof (value as EditorView).dispatch === 'function' &&
    'state' in value
  );
}

/** Dispatch a rescan transaction so the spellcheck plugin refreshes decorations.
 *  Backwards-compatible with 0 args (rescans all active views), a single
 *  `EditorView`, or `{ view?, removeWord? }` (strips matching decorations in
 *  O(D) when `removeWord` is given). */
export function requestSpellcheckRescan(
  viewOrOpts?: EditorView | SpellcheckRescanOptions,
): void {
  let targetView: EditorView | undefined;
  let removeWord: string | undefined;

  if (isEditorView(viewOrOpts)) {
    targetView = viewOrOpts;
  } else if (viewOrOpts) {
    targetView = viewOrOpts.view;
    removeWord = viewOrOpts.removeWord;
  }

  const views: Iterable<EditorView> = targetView ? [targetView] : activeViews;

  if (removeWord) {
    for (const v of views) {
      try {
        v.dispatch(v.state.tr.setMeta(REMOVE_WORD_META, removeWord));
      } catch (e) {
        console.error('spellcheck rescan failed for view:', sanitizedErr(e));
      }
    }
    return;
  }

  for (const v of views) {
    const scanner = viewFullScanners.get(v);
    if (scanner) {
      scanner();
    } else {
      try {
        v.dispatch(v.state.tr.setMeta(RESCAN_META, true));
      } catch (e) {
        console.error('spellcheck rescan failed for view:', sanitizedErr(e));
      }
    }
  }
}
