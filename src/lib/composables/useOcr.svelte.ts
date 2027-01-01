import { onDestroy } from 'svelte';
import { ocrDocuments, cancelOcrDocuments } from '../api/ocr';
import { OfflineCancelled } from '../api/invokeWithOfflineHandling';
import type { OcrFileStatus } from '../components/OcrDropZone.svelte';
import { isTauriError } from '../types/errors';
import { sanitizedErr } from '../utils/sanitizedErr';

function isCancelledError(err: unknown): boolean {
  if (isTauriError(err) && err.kind === 'Cancelled') return true;
  return (
    typeof err === 'object' &&
    err !== null &&
    (err as { name?: unknown }).name === 'AbortError'
  );
}

/**
 * Shared OCR state and handlers for the Record and Generate tabs.
 *
 * Both tabs previously carried an identical copy of this state machine
 * (per-file chip status, a monotonic batch token to guard against
 * cross-patient PHI leak on context switches, a derived text preview, and
 * a manual override the user edits). Extracting it here removes ~120
 * duplicated lines and guarantees the two tabs stay in sync.
 *
 * Svelte 5 runes ($state / $derived) are legal in a `.svelte.ts` module,
 * so the reactivity survives extraction. Callers reach the reactive values
 * via the returned getters (e.g. `ocr.ocrTextDisplay`); the underlying
 * signals are not exposed.
 */
export function useOcr(options?: { shouldCancelOnDestroy?: () => boolean }) {
  let ocrFiles = $state<OcrFileStatus[]>([]);
  let ocrLoading = $state(false);
  let ocrTextOverride = $state<string | null>(null);
  /// Monotonic batch token — incremented when context is cleared. In-flight
  /// OCR callbacks check this token before writing state, preventing cross-
  /// patient PHI leak when the user starts a new recording / switches
  /// recordings during OCR.
  let ocrBatchToken = 0;
  /// In-flight backend OCR batches owned by THIS composable instance, keyed by
  /// per-run `batchId`. Each run carries its own `AbortController` and tracked
  /// loading chip IDs so clearing/unmounting this tab (or removing all loading
  /// chips of one batch) cancels ONLY its own backend token(s) — never another
  /// tab's OCR and never a newer run.
  // eslint-disable-next-line svelte/prefer-svelte-reactivity -- internal bookkeeping, not reactive UI state
  const activeBatches = new Map<
    string,
    { chipIds: Set<string>; abortController: AbortController }
  >();

  /// Concatenation of all done-file text blocks. The user edits this in the
  /// preview textarea, but we rebuild from chips on removal. Using a derived
  /// value ensures consistency.
  const ocrText = $derived(
    ocrFiles
      .filter((f) => f.status === 'done' && f.text)
      .map((f) => `--- ${f.filename} ---\n${f.text}`)
      .join('\n\n'),
  );

  /// Mutable override of the derived text — the user can edit the preview,
  /// which overrides the derived value until reconciled or cleared.
  const ocrTextDisplay = $derived(ocrTextOverride ?? ocrText);

  /**
   * Reconcile manual edits in `ocrTextOverride` back into matching `'done'`
   * chips so clinician PHI redactions and dosage fixes survive adding a new
   * file or removing another chip.
   *
   * Only treats `--- <name> ---` lines as section headers when `<name>`
   * matches an unconsumed filename from the current `'done'` chips, so inner
   * OCR markers (`--- Page 1 ---`, `--- Sheet: Labs ---`) stay inside their
   * document's text.
   */
  function reconcileOverrideIntoDoneChips(allowSingleUnheaded: boolean): void {
    if (ocrTextOverride === null) return;
    const doneFiles = ocrFiles.filter((f) => f.status === 'done' && !f.error && f.text);
    if (doneFiles.length === 0) return;

    const normalized = ocrTextOverride.replace(/\r\n?/g, '\n');

    if (doneFiles.length === 1) {
      const file = doneFiles[0];
      const header = `--- ${file.filename} ---\n`;
      if (normalized.startsWith(header)) {
        const body = normalized.slice(header.length);
        ocrFiles = ocrFiles.map((f) => (f.id === file.id ? { ...f, text: body } : f));
      } else if (allowSingleUnheaded) {
        ocrFiles = ocrFiles.map((f) => (f.id === file.id ? { ...f, text: normalized } : f));
      }
      return;
    }

    // eslint-disable-next-line svelte/prefer-svelte-reactivity -- transient lookup maps, not reactive state
    const remainingCounts = new Map<string, number>();
    // eslint-disable-next-line svelte/prefer-svelte-reactivity -- transient lookup maps, not reactive state
    const idQueues = new Map<string, string[]>();
    for (const f of doneFiles) {
      remainingCounts.set(f.filename, (remainingCounts.get(f.filename) ?? 0) + 1);
      const q = idQueues.get(f.filename);
      if (q) q.push(f.id);
      else idQueues.set(f.filename, [f.id]);
    }

    const lines = normalized.split('\n');
    const sections: Array<{ name: string; lines: string[] }> = [];
    let current: { name: string; lines: string[] } | null = null;

    for (const line of lines) {
      const m = line.match(/^--- (.+) ---$/);
      const candidate = m?.[1];
      const remaining = candidate !== undefined ? (remainingCounts.get(candidate) ?? 0) : 0;
      if (candidate !== undefined && remaining > 0) {
        remainingCounts.set(candidate, remaining - 1);
        if (current) sections.push(current);
        current = { name: candidate, lines: [] };
      } else if (current) {
        current.lines.push(line);
      }
    }
    if (current) sections.push(current);

    if (sections.length === 0) return;

    // eslint-disable-next-line svelte/prefer-svelte-reactivity -- transient lookup map, not reactive state
    const updatedById = new Map<string, string>();
    sections.forEach((sec, idx) => {
      const secLines = [...sec.lines];
      if (idx < sections.length - 1 && secLines.length > 0 && secLines[secLines.length - 1] === '') {
        secLines.pop();
      }
      const q = idQueues.get(sec.name);
      const id = q && q.length > 0 ? q.shift() : undefined;
      if (id) {
        updatedById.set(id, secLines.join('\n'));
      }
    });

    if (updatedById.size > 0) {
      ocrFiles = ocrFiles.map((f) => {
        const nextText = updatedById.get(f.id);
        return nextText !== undefined ? { ...f, text: nextText } : f;
      });
    }
  }

  /**
   * Kick off OCR for the given file paths. Deduplicates paths, adds loading
   * chips immediately, matches results back to chips by filename within the
   * batch, and guards every state write with the batch token so a stale
   * callback (after `clearOcr()` or a context switch) cannot leak PHI into
   * a different patient's context.
   */
  async function handleOcrFilesSelected(paths: string[]) {
    // eslint-disable-next-line svelte/prefer-svelte-reactivity -- transient dedup Set, not reactive state
    const uniquePaths = [...new Set(paths)];
    if (uniquePaths.length === 0) return;
    // Preserve manual PHI redactions / dosage edits made to already-done files
    // before appending newly dropped files.
    reconcileOverrideIntoDoneChips(true);
    ocrLoading = true;
    ocrTextOverride = null; // rebuild preview cleanly once new files land
    // Capture the CURRENT token without incrementing. Only `clearOcr()`
    // bumps it — an overlapping selection (a second drop while the first
    // batch is in flight) shares the token, so both batches merge their
    // chips. Incrementing here (the old behaviour) stranded the first
    // batch's chips in `loading` forever when its results were discarded
    // as stale, pinning `ocrLoading` true.
    const myToken = ocrBatchToken;
    const batchId = crypto.randomUUID();
    const batchAbortController = new AbortController();
    const signal = batchAbortController.signal;
    // Add loading chips immediately so the user sees feedback. Track the chip
    // IDs created by THIS invocation so concurrent drops don't interfere.
    const chipIds: string[] = [];
    const pendingChips = uniquePaths.map((p) => {
      const id = crypto.randomUUID();
      chipIds.push(id);
      const filename = p.split(/[/\\]/).pop() || p;
      return {
        id,
        filename,
        path: p,
        status: 'loading' as const,
        pageCount: 0,
        text: '',
      };
    });
    ocrFiles = [...ocrFiles, ...pendingChips];
    // eslint-disable-next-line svelte/prefer-svelte-reactivity -- transient lookup Set, not reactive state
    const idSet = new Set(chipIds);
    // eslint-disable-next-line svelte/prefer-svelte-reactivity -- internal bookkeeping, not reactive UI state
    activeBatches.set(batchId, { chipIds: new Set(chipIds), abortController: batchAbortController });

    try {
      const results = await ocrDocuments(uniquePaths, { signal, batchId });
      if (myToken !== ocrBatchToken || signal.aborted) return; // Stale — context was cleared or batch cancelled.
      // Match results to THIS invocation's chips: prefer exact `result.path`
      // match, falling back to a per-filename FIFO queue so same-basename
      // files from different directories in one batch never collide.
      // eslint-disable-next-line svelte/prefer-svelte-reactivity -- transient lookup maps, not reactive state
      const byPath = new Map<string, number>();
      // eslint-disable-next-line svelte/prefer-svelte-reactivity -- transient lookup maps, not reactive state
      const byFilename = new Map<string, number[]>();
      // eslint-disable-next-line svelte/prefer-svelte-reactivity -- transient lookup set, not reactive state
      const usedIndices = new Set<number>();

      results.forEach((r, idx) => {
        if (r.path && !byPath.has(r.path)) {
          byPath.set(r.path, idx);
        }
        const queue = byFilename.get(r.filename);
        if (queue) {
          queue.push(idx);
        } else {
          byFilename.set(r.filename, [idx]);
        }
      });

      // Pass 1: exact path matches first so canonical path matches claim their
      // slot before any filename-queue fallback runs.
      // eslint-disable-next-line svelte/prefer-svelte-reactivity -- transient lookup map, not reactive state
      const matchedByChipId = new Map<string, number>();
      for (const f of ocrFiles) {
        if (!idSet.has(f.id) || !f.path) continue;
        const idx = byPath.get(f.path);
        if (idx !== undefined && !usedIndices.has(idx)) {
          usedIndices.add(idx);
          matchedByChipId.set(f.id, idx);
        }
      }

      // Pass 2: FIFO filename fallback for remaining batch chips (e.g. macOS
      // /var -> /private/var canonicalization or results without `path`).
      for (const f of ocrFiles) {
        if (!idSet.has(f.id) || matchedByChipId.has(f.id)) continue;
        const queue = byFilename.get(f.filename);
        if (!queue) continue;
        while (queue.length > 0) {
          const idx = queue.shift()!;
          if (!usedIndices.has(idx)) {
            usedIndices.add(idx);
            matchedByChipId.set(f.id, idx);
            break;
          }
        }
      }

      ocrFiles = ocrFiles.map((f) => {
        if (!idSet.has(f.id)) return f; // not our chip
        const idx = matchedByChipId.get(f.id);
        const result = idx !== undefined ? results[idx] : undefined;
        if (result) {
          if (result.error) {
            return {
              ...f,
              status: 'error' as const,
              pageCount: result.page_count,
              text: '',
              error: result.error,
            };
          }
          return {
            ...f,
            status: 'done' as const,
            pageCount: result.page_count,
            text: result.text,
            error: null,
          };
        }
        return { ...f, status: 'error' as const, error: 'Extraction failed' };
      });
    } catch (e) {
      if (myToken !== ocrBatchToken || signal.aborted) return; // Stale — context was cleared or batch cancelled.
      const isOfflineCancelled = e instanceof OfflineCancelled;
      const isCancelled = isCancelledError(e);
      ocrFiles = ocrFiles.map((f) =>
        idSet.has(f.id)
          ? {
              ...f,
              status: 'error' as const,
              error: isOfflineCancelled
                ? 'Cancelled (server offline)'
                : isCancelled
                  ? 'Cancelled'
                  : 'OCR failed',
            }
          : f,
      );
      if (!isOfflineCancelled && !isCancelled) {
        console.error('OCR failed:', sanitizedErr(e));
      }
    } finally {
      activeBatches.delete(batchId);
      // Only touch loading state if this batch was not invalidated by clearOcr().
      if (myToken === ocrBatchToken) {
        ocrLoading = ocrFiles.some((f) => f.status === 'loading');
      }
    }
  }

  function handleOcrTextChange(text: string) {
    ocrTextOverride = text;
  }

  function handleRemoveOcrFile(id: string) {
    const removed = ocrFiles.find((f) => f.id === id);
    if (!removed) return;
    if (removed.status !== 'done') {
      // Removing an error/loading chip never affected `ocrText` — keep any
      // clinician redactions/edits in `ocrTextOverride` untouched.
      ocrFiles = ocrFiles.filter((f) => f.id !== id);
      if (removed.status === 'loading') {
        for (const [batchId, entry] of activeBatches) {
          if (entry.chipIds.delete(id) && entry.chipIds.size === 0) {
            activeBatches.delete(batchId);
            entry.abortController.abort();
            void cancelOcrDocuments(batchId);
          }
        }
      }
      ocrLoading = ocrFiles.some((f) => f.status === 'loading');
      return;
    }
    // Preserve structured per-file edits on remaining done chips before
    // removing the chip and rebuilding the preview.
    reconcileOverrideIntoDoneChips(false);
    ocrFiles = ocrFiles.filter((f) => f.id !== id);
    ocrLoading = ocrFiles.some((f) => f.status === 'loading');
    ocrTextOverride = null; // rebuild from remaining chips
  }

  /**
   * Reset all OCR state and invalidate any in-flight callbacks by bumping
   * the batch token. Called on context switches (new recording / recording
   * change) so OCR text from one patient never leaks into another's context.
   */
  function clearOcr() {
    const batchesToCancel = [...activeBatches.entries()];
    activeBatches.clear();
    ocrFiles = [];
    ocrLoading = false;
    ocrTextOverride = null;
    ocrBatchToken++; // Invalidate any in-flight OCR callbacks.
    for (const [batchId, entry] of batchesToCancel) {
      entry.abortController.abort();
      void cancelOcrDocuments(batchId);
    }
  }

  // Cancel any in-flight backend OCR job when the owning component unmounts
  // (e.g. tab switch mid-OCR). Guarded with try/catch so direct unit tests
  // calling `useOcr()` outside a Svelte component context do not throw.
  try {
    onDestroy(() => {
      if (!options?.shouldCancelOnDestroy || options.shouldCancelOnDestroy()) {
        clearOcr();
      }
    });
  } catch {
    // Called outside a Svelte component initialization context (e.g. unit tests).
  }

  return {
    get ocrFiles() {
      return ocrFiles;
    },
    get ocrLoading() {
      return ocrLoading;
    },
    get ocrText() {
      return ocrText;
    },
    get ocrTextDisplay() {
      return ocrTextDisplay;
    },
    get ocrTextOverride() {
      return ocrTextOverride;
    },
    handleOcrFilesSelected,
    handleOcrTextChange,
    handleRemoveOcrFile,
    clearOcr,
  };
}
