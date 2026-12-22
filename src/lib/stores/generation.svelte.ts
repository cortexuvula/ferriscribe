import type { GenerationProgressStats } from '../types';
import { cancelGeneration } from '../api/generation';

export type GeneratingType = 'soap' | 'referral' | 'letter' | 'peer_discussion' | null;

export interface GenerationState {
  /** Which document type is currently being generated, or null if idle. */
  generating: GeneratingType;
  /** Recording the UI-started generation belongs to — progress events for
   *  any other recording (e.g. a background pipeline run) are ignored. */
  generatingRecordingId: string | null;
  /** True while a user-initiated cancellation is in flight for the active generation. */
  cancelling: boolean;
  /** Live progress text from the backend event. */
  progressStatus: string | null;
  /** Live streaming throughput while a generation is in flight, else null.
   *  Counts and durations only — never content. */
  progress: GenerationProgressStats | null;
  /** Error message from the last generation attempt. */
  error: string | null;
  /** Recording that the last error belongs to, so switching recordings
   *  never displays or retries another patient's error. */
  errorRecordingId: string | null;
  /** The type that was generating when the last error occurred, for retry. */
  lastFailedType: GeneratingType;
}

class GenerationStore {
  private nextRunId = 0;
  private activeRunId: number | null = null;

  state = $state<GenerationState>({
    generating: null,
    generatingRecordingId: null,
    cancelling: false,
    progressStatus: null,
    progress: null,
    error: null,
    errorRecordingId: null,
    lastFailedType: null,
  });

  startGenerating(
    type: 'soap' | 'referral' | 'letter' | 'peer_discussion',
    recordingId: string,
  ): number {
    const runId = ++this.nextRunId;
    this.activeRunId = runId;
    this.state = {
      ...this.state,
      generating: type,
      generatingRecordingId: recordingId,
      cancelling: false,
      error: null,
      errorRecordingId: null,
      lastFailedType: null,
      progressStatus: null,
      progress: null,
    };
    return runId;
  }

  setProgress(status: string) {
    if (this.state.cancelling) return;
    this.state = { ...this.state, progressStatus: status };
  }

  /** Set live streaming stats, or pass null to clear them. Cleared on every
   *  lifecycle transition (start/finish/error) so the UI never depends on a
   *  terminal backend event — some flows emit only live stats. */
  setProgressStats(p: GenerationProgressStats | null) {
    if (this.state.cancelling) return;
    this.state = { ...this.state, progress: p };
  }

  /** Cancel the active generation on the backend. Keeps `cancelling: true`
   *  while the active request unwinds (the caller's `Cancelled` catch calls
   *  `finish(runId)`). If the backend reports no active lock yet (early click
   *  before `acquire_generation_lock`), retries briefly while the run is still
   *  in flight and never calls `finish()` prematurely while unsettled.
   *  Never sets a failure error or toast on intentional cancel. */
  async cancel(retryDelaysMs: readonly number[] = [50, 100, 150]): Promise<boolean> {
    const recordingId = this.state.generatingRecordingId;
    const runId = this.activeRunId;
    if (
      this.state.generating === null ||
      !recordingId ||
      runId === null ||
      this.state.cancelling
    ) {
      return false;
    }
    this.state = {
      ...this.state,
      cancelling: true,
      progressStatus: 'Cancelling…',
      progress: null,
    };
    try {
      let cancelled = await cancelGeneration(recordingId);
      for (const delayMs of retryDelaysMs) {
        if (cancelled || this.activeRunId !== runId) break;
        await new Promise<void>((resolve) => setTimeout(resolve, delayMs));
        if (this.activeRunId !== runId) break;
        cancelled = await cancelGeneration(recordingId);
      }
      if (!cancelled && this.activeRunId === runId) {
        // Keep `generating` active while the frontend invoke promise is still
        // unsettled so a subsequent run cannot race with the in-flight one.
        // Clear `cancelling` so the user can retry Cancel if needed.
        this.state = {
          ...this.state,
          cancelling: false,
          progressStatus: null,
        };
      }
      return cancelled;
    } catch (e) {
      if (this.activeRunId === runId) {
        this.state = { ...this.state, cancelling: false, progressStatus: null };
      }
      throw e;
    }
  }

  setError(error: string, recordingId?: string | null, runId?: number): boolean {
    if (runId !== undefined && this.activeRunId !== runId) {
      return false;
    }
    this.activeRunId = null;
    // Preserve the generating type and recording id so the error banner and
    // Retry affordance stay strictly scoped to the recording that failed.
    const targetRecordingId =
      recordingId !== undefined ? recordingId : this.state.generatingRecordingId;
    this.state = {
      ...this.state,
      generating: null,
      generatingRecordingId: null,
      cancelling: false,
      progressStatus: null,
      progress: null,
      error,
      errorRecordingId: targetRecordingId,
      lastFailedType: this.state.generating,
    };
    return true;
  }

  finish(runId?: number): boolean {
    if (runId !== undefined && this.activeRunId !== runId) {
      return false;
    }
    this.activeRunId = null;
    this.state = {
      ...this.state,
      generating: null,
      generatingRecordingId: null,
      cancelling: false,
      progressStatus: null,
      progress: null,
      error: null,
      errorRecordingId: null,
      lastFailedType: null,
    };
    return true;
  }

  clearError() {
    this.state = {
      ...this.state,
      error: null,
      errorRecordingId: null,
      lastFailedType: null,
    };
  }
}

export const generation = new GenerationStore();
