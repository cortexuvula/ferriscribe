import type { GenerationProgressStats } from '../types';

export type GeneratingType = 'soap' | 'referral' | 'letter' | 'peer_discussion' | null;

export interface GenerationState {
  /** Which document type is currently being generated, or null if idle. */
  generating: GeneratingType;
  /** Recording the UI-started generation belongs to — progress events for
   *  any other recording (e.g. a background pipeline run) are ignored. */
  generatingRecordingId: string | null;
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
  state = $state<GenerationState>({
    generating: null,
    generatingRecordingId: null,
    progressStatus: null,
    progress: null,
    error: null,
    errorRecordingId: null,
    lastFailedType: null,
  });

  startGenerating(type: 'soap' | 'referral' | 'letter' | 'peer_discussion', recordingId: string) {
    this.state = {
      ...this.state,
      generating: type,
      generatingRecordingId: recordingId,
      error: null,
      errorRecordingId: null,
      lastFailedType: null,
      progressStatus: null,
      progress: null,
    };
  }

  setProgress(status: string) {
    this.state = { ...this.state, progressStatus: status };
  }

  /** Set live streaming stats, or pass null to clear them. Cleared on every
   *  lifecycle transition (start/finish/error) so the UI never depends on a
   *  terminal backend event — some flows emit only live stats. */
  setProgressStats(p: GenerationProgressStats | null) {
    this.state = { ...this.state, progress: p };
  }

  setError(error: string, recordingId?: string | null) {
    // Preserve the generating type and recording id so the error banner and
    // Retry affordance stay strictly scoped to the recording that failed.
    const targetRecordingId =
      recordingId !== undefined ? recordingId : this.state.generatingRecordingId;
    this.state = {
      ...this.state,
      generating: null,
      generatingRecordingId: null,
      progressStatus: null,
      progress: null,
      error,
      errorRecordingId: targetRecordingId,
      lastFailedType: this.state.generating,
    };
  }

  finish() {
    this.state = {
      ...this.state,
      generating: null,
      generatingRecordingId: null,
      progressStatus: null,
      progress: null,
      error: null,
      errorRecordingId: null,
      lastFailedType: null,
    };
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
