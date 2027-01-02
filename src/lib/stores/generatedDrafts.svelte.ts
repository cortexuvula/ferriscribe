import {
  listGeneratedDrafts,
  getGeneratedDraft,
  applyGeneratedDraft,
  dismissGeneratedDraft,
  retryPreserveGeneratedDraft,
  discardRetryGeneratedDraft,
  type DraftSummary,
  type DraftDetail,
  type ApplyDraftResult,
} from '../api/generatedDrafts';
import { recordings, selectRecording } from './recordings.svelte';
import type { ContentField } from '../api/editOperations';
import { editorFrontier } from './editorFrontier';
import { editLedger } from './editLedger.svelte';
import { toasts } from './toasts.svelte';
import { log } from '../api/logging';
import { isTauriError } from '../types/errors';
import { sanitizedErr } from '../utils/sanitizedErr';

export interface DraftInspection {
  readonly draftId: string;
  readonly recordingId: string;
  readonly incarnation: string;
  readonly field: ContentField;
  readonly generation: string;
  readonly text: string;
  readonly frontier: ReturnType<typeof editorFrontier.capture>;
}

/**
 * Stage17 E2 conflict-draft review state (W1): the unapplied encrypted
 * drafts (and session-memory `preservation_failed` entries) for the
 * currently selected ACTIVE recording, with revision-qualified Apply,
 * idempotent Dismiss, and Retry Save Draft actions.
 *
 * Truthful outcomes only: Apply passes the IDENTITY BOUND TO THE INSPECTED
 * TEXT (an explicit coherent Preview of the already-adopted frontier
 * identity — never draft-observation fallback or fresh click-time rebase),
 * so an intervening edit returns a typed conflict (never an overwrite), and
 * a successful Apply refreshes the recording through Stage16's
 * identity-sandwiched delivery path.
 */
class GeneratedDraftsStore {
  state = $state<{
    drafts: DraftSummary[];
    loading: boolean;
    /** The recording the current list belongs to (guards stale loads). */
    recordingId: string | null;
  }>({
    drafts: [],
    loading: false,
    recordingId: null,
  });

  /** Monotonic request epoch: only the LATEST load's response may apply. */
  private loadEpoch = 0;
  /** An inspection owns the text AND identity displayed together. */
  private inspections = new Map<string, DraftInspection>();
  /** Unknown transport outcome: retry the exact tuple, never silently rebase. */
  private pendingApplyOps = new Map<string, Parameters<typeof applyGeneratedDraft>[0]>();

  inspect(draft: DraftSummary): DraftInspection | null {
    const rec = recordings.selectedRecording;
    const identity = rec && editorFrontier.identity(rec.id);
    const field = draft.field as ContentField;
    if (!rec || rec.id !== draft.recordingId || !identity) {
      toasts.error('Preview requires a coherently loaded recording identity. Refresh and try again.');
      return null;
    }
    const target = { recordingId: rec.id, incarnation: identity.incarnation, field };
    if (editLedger.needsAttention(target)) {
      toasts.error('Save or reconcile unsaved clinician text before Preview and Apply.');
      return null;
    }
    const durable = field === 'synopsis' ? rec.metadata?.synopsis : rec[field];
    const receipt = editLedger.savedReceipt(target);
    const generation = receipt && BigInt(receipt.resultGeneration) > BigInt(identity.generations[field])
      ? receipt.resultGeneration : identity.generations[field];
    const inspection: DraftInspection = Object.freeze({
      draftId: draft.draftId, recordingId: rec.id, incarnation: identity.incarnation, field, generation,
      text: editorFrontier.value(target, typeof durable === 'string' ? durable : ''),
      frontier: editorFrontier.capture(rec.id),
    });
    this.inspections.set(draft.draftId, inspection);
    return inspection;
  }

  inspectionCurrent(inspection: DraftInspection): boolean {
    return recordings.selectedRecording?.id === inspection.recordingId &&
      editorFrontier.identity(inspection.recordingId)?.incarnation === inspection.incarnation &&
      editorFrontier.matches(inspection.frontier) &&
      !editLedger.needsAttention(inspection);
  }

  invalidateInspection(draftId: string): void { this.inspections.delete(draftId); }

  /** Unapplied + preservation-failed drafts worth surfacing. Defensive
   * against a backend that predates the command (undefined response). */
  reviewable = $derived(
    (this.state.drafts ?? []).filter(
      (d) => d.lifecycleState === 'unapplied' || d.lifecycleState === 'preservation_failed',
    ),
  );

  /** Load drafts for the selected recording (no-op without one). */
  async load(): Promise<void> {
    const rec = recordings.selectedRecording;
    if (!rec) {
      this.loadEpoch += 1;
      this.state = { drafts: [], loading: false, recordingId: null };
      return;
    }
    const recordingId = rec.id;
    const epoch = ++this.loadEpoch;
    // W1 isolation: switching selections clears the prior recording's drafts
    // IMMEDIATELY (before the new list resolves) so a foreign recording's
    // output can never surface under the new selection. Reloading the SAME
    // recording preserves the current list until the refresh settles so the
    // banner never flashes empty mid-refresh.
    const switchingRecording = this.state.recordingId !== recordingId;
    this.state = {
      drafts: switchingRecording ? [] : this.state.drafts,
      loading: true,
      recordingId,
    };
    try {
      // Older backends without the command resolve undefined — degrade to
      // an empty list instead of crashing the banner.
      const drafts = (await listGeneratedDrafts(recordingId, false)) ?? [];
      if (this.loadEpoch !== epoch || this.state.recordingId !== recordingId) return; // stale response
      this.state = { drafts, loading: false, recordingId };
    } catch (e) {
      if (this.loadEpoch !== epoch || this.state.recordingId !== recordingId) return;
      // Missing command (older backend) degrades silently; real errors log.
      log.warn('Generated drafts list failed', {
        recordingId,
        error: sanitizedErr(e),
        ...(isTauriError(e) ? { errorKind: e.kind } : {}),
      });
      this.state = { drafts: [], loading: false, recordingId };
    }
  }

  /** Full detail for preview. */
  async detail(draftId: string): Promise<DraftDetail | null> {
    try {
      return await getGeneratedDraft(draftId);
    } catch (e) {
      log.warn('Generated draft detail failed', {
        draftId,
        error: sanitizedErr(e),
        ...(isTauriError(e) ? { errorKind: e.kind } : {}),
      });
      return null;
    }
  }

  /** Apply only a valid explicit preview; unknown ACK retries the exact request. */
  async apply(draft: DraftSummary): Promise<ApplyDraftResult | null> {
    const rec = recordings.selectedRecording;
    if (!rec) return null;
    try {
      const key = draft.draftId;
      let request = this.pendingApplyOps.get(key);
      if (!request) {
        const inspected = this.inspections.get(key);
        if (!inspected || !this.inspectionCurrent(inspected) || inspected.recordingId !== draft.recordingId) {
          this.invalidateInspection(key);
          toasts.error('Preview the current clinician text before Apply Draft.');
          return null;
        }
        request = {
          draftId: key, expectedRecordingId: inspected.recordingId,
          expectedIncarnation: inspected.incarnation, expectedField: inspected.field,
          expectedGeneration: inspected.generation, operationId: crypto.randomUUID(),
        };
        this.pendingApplyOps.set(key, request);
      }
      const targetRecordingId = request.expectedRecordingId;
      if (rec.id !== targetRecordingId || editorFrontier.identity(rec.id)?.incarnation !== request.expectedIncarnation) {
        toasts.error('Return to the original recording to reconcile the pending Apply.');
        return null;
      }
      const result = await applyGeneratedDraft(request);
      this.pendingApplyOps.delete(key);
      this.invalidateInspection(key);
      if (result.status === 'applied' || result.status === 'replayed') {
        toasts.success('Draft applied');
        // Coherent refresh through the Stage16 identity-sandwiched path.
        // Only refresh if the clinician is still viewing this recording —
        // never hijack selection back to another patient, and sequence
        // selectRecording before load() so drafts reload against the
        // updated selection rather than racing it.
        if (recordings.selectedRecording?.id === targetRecordingId) {
          await selectRecording(targetRecordingId);
          if (recordings.selectedRecording?.id === targetRecordingId) {
            await this.load();
          }
        }
      } else if (result.status === 'conflict') {
        // The bound identity was stale. After a conflict the user must
        // re-review; a new explicit apply should mint a FRESH operation id.
        this.pendingApplyOps.delete(draft.draftId || draft.jobId);
        toasts.error(
          'Intervening edit detected — the draft was not applied. Review the current text and retry.',
        );
        if (recordings.selectedRecording?.id === targetRecordingId) {
          await selectRecording(targetRecordingId);
          if (recordings.selectedRecording?.id === targetRecordingId) {
            await this.load();
          }
        }
      } else {
        toasts.error(`Apply failed: ${result.message}`);
      }
      return result;
    } catch (e) {
      toasts.error(`Apply failed: ${sanitizedErr(e)}`);
      return null;
    }
  }

  /** Dismiss Draft (idempotent; never touches recording text). For
   *  unpersisted `retry_memory` / `preservation_failed` entries, routes to
   *  `discardRetry` so the session-memory entry is cleared cleanly and
   *  cannot block Quit/Close/Restart. */
  async dismiss(draft: DraftSummary): Promise<void> {
    if (draft.source === 'retry_memory' || draft.lifecycleState === 'preservation_failed') {
      await this.discardRetry(draft);
      return;
    }
    try {
      await dismissGeneratedDraft(draft.draftId);
      this.pendingApplyOps.delete(draft.draftId);
      this.invalidateInspection(draft.draftId);
      toasts.success('Draft dismissed');
      await this.load();
    } catch (e) {
      toasts.error(`Dismiss failed: ${sanitizedErr(e)}`);
    }
  }

  /** Explicitly discard an unpersisted session-memory `preservation_failed`
   *  retry draft so an unpersistable entry cannot block Quit/Close/Restart.
   *  Never touches clinician recording text. */
  async discardRetry(draft: DraftSummary): Promise<boolean> {
    try {
      const removed = await discardRetryGeneratedDraft(draft.jobId);
      this.pendingApplyOps.delete(draft.draftId || draft.jobId);
      if (draft.draftId) this.invalidateInspection(draft.draftId);
      toasts.success(removed ? 'Draft discarded' : 'Draft already resolved');
      await this.load();
      return true;
    } catch (e) {
      toasts.error(`Discard failed: ${sanitizedErr(e)}`);
      return false;
    }
  }

  /** Resolve recovery by its owner recording, independently of UI selection. */
  async retrySaveRecording(recordingId: string): Promise<boolean> {
    try {
      const held = (await listGeneratedDrafts(recordingId, false) ?? []).filter(d =>
        d.recordingId === recordingId && d.lifecycleState === 'preservation_failed');
      if (!held.length) {
        toasts.error('No unsaved generated draft was found for this pipeline recording. Nothing was saved.');
        return false;
      }
      let saved = true;
      for (const draft of held) saved = (await this.retrySave(draft)) && saved;
      return saved;
    } catch (e) {
      toasts.error(`Retry save lookup failed: ${sanitizedErr(e)}; retained output was not discarded.`);
      return false;
    }
  }

  /** Retry Save Draft for a session-memory `preservation_failed` entry. */
  async retrySave(draft: DraftSummary): Promise<boolean> {
    try {
      const saved = await retryPreserveGeneratedDraft(draft.jobId);
      if (!saved?.draftId) throw new Error('Retry save was not confirmed; retained output remains unresolved.');
      toasts.success('Draft saved to the encrypted local store');
      await this.load();
      return true;
    } catch (e) {
      toasts.error(`Retry save failed: ${sanitizedErr(e)}`);
      return false;
    }
  }

  /** Evict all in-memory draft summaries, cached clinical-text inspections
   *  (PHI), and pending apply operations for trashed or permanently purged
   *  recordings. Bumps `loadEpoch` when the active list belongs to an
   *  evicted recording so an in-flight `load()` cannot repopulate it. */
  evictRecordings(ids: Iterable<string>): void {
    const idSet = new Set(ids);
    if (idSet.size === 0) return;

    for (const [draftId, inspection] of this.inspections) {
      if (idSet.has(inspection.recordingId)) {
        this.inspections.delete(draftId);
      }
    }
    for (const [key, req] of this.pendingApplyOps) {
      if (idSet.has(req.expectedRecordingId)) {
        this.pendingApplyOps.delete(key);
      }
    }

    const evictStateRecording =
      this.state.recordingId !== null && idSet.has(this.state.recordingId);
    const hasMatchingDraft = this.state.drafts.some((d) => idSet.has(d.recordingId));
    if (evictStateRecording) {
      this.loadEpoch += 1;
      this.state = { drafts: [], loading: false, recordingId: null };
    } else if (hasMatchingDraft) {
      this.state = {
        ...this.state,
        drafts: this.state.drafts.filter((d) => !idSet.has(d.recordingId)),
      };
    }
  }

  /** Test-only reset. */
  resetForTests(): void {
    this.loadEpoch = 0;
    this.pendingApplyOps.clear();
    this.inspections.clear();
    this.state = { drafts: [], loading: false, recordingId: null };
  }
}

export const generatedDrafts = new GeneratedDraftsStore();

// Re-export for the component's prop typing.
export type { DraftSummary, DraftDetail };
export { editLedger };