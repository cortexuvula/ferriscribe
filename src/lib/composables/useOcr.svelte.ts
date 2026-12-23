import { ocrDocuments } from '../api/ocr';
import { OfflineCancelled } from '../api/invokeWithOfflineHandling';
import type { OcrFileStatus } from '../components/OcrDropZone.svelte';
import { sanitizedErr } from '../utils/sanitizedErr';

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
export function useOcr() {
  let ocrFiles = $state<OcrFileStatus[]>([]);
  let ocrLoading = $state(false);
  let ocrTextOverride = $state<string | null>(null);
  /// Monotonic batch token — incremented when context is cleared. In-flight
  /// OCR callbacks check this token before writing state, preventing cross-
  /// patient PHI leak when the user starts a new recording / switches
  /// recordings during OCR.
  let ocrBatchToken = 0;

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
  /// which overrides the derived value until a file is added/removed.
  const ocrTextDisplay = $derived(ocrTextOverride ?? ocrText);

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
    ocrLoading = true;
    ocrTextOverride = null; // reset manual edits when new files arrive
    // Capture the CURRENT token without incrementing. Only `clearOcr()`
    // bumps it — an overlapping selection (a second drop while the first
    // batch is in flight) shares the token, so both batches merge their
    // chips. Incrementing here (the old behaviour) stranded the first
    // batch's chips in `loading` forever when its results were discarded
    // as stale, pinning `ocrLoading` true.
    const myToken = ocrBatchToken;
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

    try {
      const results = await ocrDocuments(uniquePaths);
      if (myToken !== ocrBatchToken) return; // Stale — context was cleared.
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
      if (myToken !== ocrBatchToken) return; // Stale — context was cleared.
      ocrFiles = ocrFiles.map((f) =>
        idSet.has(f.id)
          ? {
              ...f,
              status: 'error' as const,
              error: e instanceof OfflineCancelled ? null : 'OCR failed',
            }
          : f,
      );
      if (!(e instanceof OfflineCancelled)) {
        console.error('OCR failed:', sanitizedErr(e));
      }
    } finally {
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
    ocrFiles = [];
    ocrLoading = false;
    ocrTextOverride = null;
    ocrBatchToken++; // Invalidate any in-flight OCR callbacks.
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
