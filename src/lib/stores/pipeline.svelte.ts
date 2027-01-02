import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import { processRecording, cancelPipeline } from '../api/pipeline';
import { recordings, selectRecording } from './recordings.svelte';
import { generatedDrafts } from './generatedDrafts.svelte';
import { settings } from './settings.svelte';
import { playSoapCompleteChime } from '../utils/notificationSound';
import { log } from '../api/logging';
import { isTauriError } from '../types/errors';
import { sanitizedErr } from '../utils/sanitizedErr';
import { OfflineCancelled } from '../api/invokeWithOfflineHandling';
import type { GenerationProgressStats, PatientContext } from '../types';

export type PipelineStage =
  | 'idle'
  | 'transcribing'
  | 'generating_soap'
  | 'completed'
  | 'cancelled'
  | 'failed'
  /** Stage17 E2 (W1): truthful non-applied terminals — never a success. */
  | 'draft_retained'
  | 'preservation_failed';

export function isPipelineInFlight(stage: PipelineStage | undefined): boolean {
  return stage === 'transcribing' || stage === 'generating_soap';
}

export function isPipelineTerminal(stage: PipelineStage | undefined): boolean {
  return (
    stage === 'completed' ||
    stage === 'cancelled' ||
    stage === 'failed' ||
    stage === 'draft_retained' ||
    stage === 'preservation_failed'
  );
}

export interface PipelineEntry {
  recordingId: string;
  stage: PipelineStage;
  /** Granular sub-stage emitted by `"transcription-stage"` while in
   *  `transcribing` (e.g. "loading", "transcribing", "diarizing", "refining"),
   *  or null when not yet reported / outside `transcribing`. */
  transcriptionStage?: string | null;
  error: string | null;
  /** User-facing warning (e.g. diarization skipped). Null when no warning. */
  warning: string | null;
  /** Live streaming generation throughput while in `generating_soap`, else null.
   *  Counts and durations only — never content. */
  progress: GenerationProgressStats | null;
  /** PHI-free waiting message while SOAP generation is queued. */
  statusText?: string | null;
  /** Wall-clock ms at pipeline launch — for the elapsed-time counter. */
  startedAt: number;
  /** Wall-clock ms when the stage reached `completed` or `failed`. Null while in-flight. */
  finishedAt: number | null;
}

interface PipelineState {
  /** The most recent pipeline (shown on Record tab). */
  current: PipelineEntry | null;
  /** All active pipelines keyed by recording ID. */
  active: Record<string, PipelineEntry>;
}

class PipelineStore {
  state = $state<PipelineState>({
    current: null,
    active: {},
  });

  private progressUnlisten: UnlistenFn | null = null;
  private transcriptionStageUnlisten: UnlistenFn | null = null;
  private diarizationWarningUnlisten: UnlistenFn | null = null;
  private diarizationFailedUnlisten: UnlistenFn | null = null;
  private initEpoch = 0;

  // Monotonic per-launch run IDs keyed by recording ID so rapid retries or
  // duplicate launches within the same millisecond can never collide on
  // Date.now() fencing.
  private nextRunId = 0;
  private activeRunIds = new Map<string, number>();

  // Track pending 30s cleanup timers per recording-id so we can cancel them
  // if the pipeline is re-launched or removed before the timer fires. Without
  // this, a stale timer from a prior run could clobber a freshly launched
  // entry for the same recording id.
  private pendingCleanups = new Map<string, ReturnType<typeof setTimeout>>();

  private teardownListeners() {
    this.progressUnlisten?.();
    this.progressUnlisten = null;
    this.transcriptionStageUnlisten?.();
    this.transcriptionStageUnlisten = null;
    this.diarizationWarningUnlisten?.();
    this.diarizationWarningUnlisten = null;
    this.diarizationFailedUnlisten?.();
    this.diarizationFailedUnlisten = null;
  }

  /** True when a pipeline for `recordingId` is currently transcribing or generating SOAP. */
  isActive(recordingId: string): boolean {
    return isPipelineInFlight(this.state.active[recordingId]?.stage);
  }

  /** Update live streaming generation stats for a recording whose pipeline is
   *  currently in `generating_soap`. Events for unknown recordings or entries
   *  outside `generating_soap` are ignored so unrelated or terminal pipelines
   *  are never polluted. */
  setProgressStats(recordingId: string, progress: GenerationProgressStats | null) {
    const prior = this.state.active[recordingId];
    if (!prior || prior.stage !== 'generating_soap') return;
    if (prior.progress === null && progress === null) return;
    const updated: PipelineEntry = { ...prior, progress, statusText: progress ? null : prior.statusText };
    const isCurrent = this.state.current?.recordingId === recordingId;
    this.state = {
      ...this.state,
      current: isCurrent ? updated : this.state.current,
      active: { ...this.state.active, [recordingId]: updated },
    };
  }

  /** Waiting text belongs only to an active SOAP generation. */
  setStatusText(recordingId: string, statusText: string | null) {
    const prior = this.state.active[recordingId];
    if (!prior || prior.stage !== 'generating_soap' || prior.statusText === statusText) return;
    const updated: PipelineEntry = { ...prior, statusText };
    this.state = {
      ...this.state,
      current: this.state.current?.recordingId === recordingId ? updated : this.state.current,
      active: { ...this.state.active, [recordingId]: updated },
    };
  }

  private scheduleCleanup(recordingId: string, delayMs: number) {
    // Cancel any existing cleanup for this recording before scheduling a new one.
    const existing = this.pendingCleanups.get(recordingId);
    if (existing) clearTimeout(existing);

    // Capture the id by value via the function parameter (which is a fresh
    // binding on each call), so the closure can't see a reassigned outer var.
    const id = recordingId;
    const handle = setTimeout(() => {
      this.pendingCleanups.delete(id);
      // Only remove if the entry is still in a terminal state — a
      // re-launched pipeline for the same recording ID should not be
      // cleaned up by a stale timer from the previous run.
      const existingEntry = this.state.active[id];
      if (
        !existingEntry ||
        existingEntry.stage === 'completed' ||
        existingEntry.stage === 'cancelled' ||
        existingEntry.stage === 'failed' ||
        existingEntry.stage === 'draft_retained' ||
        existingEntry.stage === 'preservation_failed'
      ) {
        const { [id]: _, ...rest } = this.state.active;
        this.state = { ...this.state, active: rest };
      }
    }, delayMs);

    this.pendingCleanups.set(id, handle);
  }

  /** Start listening for backend pipeline events. Call once on app mount. */
  async init() {
    this.teardownListeners();
    const epoch = ++this.initEpoch;

    const progressUnlisten = await listen<{ recording_id: string; stage: string; error?: string }>(
      'pipeline-progress',
      (event) => {
        const { recording_id, stage, error } = event.payload;
        // Stage17 E2 (W1): the non-applied Stage17 outcomes are terminal
        // too — the pipeline stops there and never claims completion.
        const isTerminal =
          stage === 'completed' ||
          stage === 'cancelled' ||
          stage === 'failed' ||
          stage === 'draft_retained' ||
          stage === 'preservation_failed';
        const prior = this.state.active[recording_id];
        const isCurrent = this.state.current?.recordingId === recording_id;
        const nextStage = stage as PipelineStage;
        const entry: PipelineEntry = {
          recordingId: recording_id,
          stage: nextStage,
          transcriptionStage: nextStage === 'transcribing' ? (prior?.transcriptionStage ?? null) : null,
          error: error ? sanitizedErr(error) : null,
          // Carry forward any warning set by a prior event (e.g. diarization-warning).
          warning: prior?.warning ?? null,
          // Keep live streaming stats only while in `generating_soap`; clear on
          // any transition out of `generating_soap` or into a terminal stage.
          progress: nextStage === 'generating_soap' ? (prior?.progress ?? null) : null,
          statusText: nextStage === 'generating_soap' ? (prior?.statusText ?? null) : null,
          // Preserve the launch timestamp across stage transitions. If we
          // missed the launch (e.g. HMR reloaded the store mid-pipeline),
          // fall back to now — ETA will be slightly off but usable.
          startedAt: prior?.startedAt ?? Date.now(),
          // Freeze the clock when we hit a terminal state.
          finishedAt: isTerminal
            ? (prior?.finishedAt ?? Date.now())
            : null,
        };
        this.state = {
          ...this.state,
          current: isCurrent ? entry : this.state.current,
          active: { ...this.state.active, [recording_id]: entry },
        };

        // Clean up terminal entries from active map after a delay.
        // Stage17 E2 (W1): the success chime, the "completed" log line and
        // the auto-select fire ONLY for a genuinely applied completion —
        // a retained draft or a preservation failure shows its truthful
        // terminal stage, never a success toast or the completion chime.
        if (isTerminal) {
          if (stage === 'failed') {
            log.error('Pipeline failed', { recording_id, error: sanitizedErr(error ?? '') });
          } else if (stage === 'cancelled') {
            log.info('Pipeline cancelled', { recording_id });
          } else if (stage === 'completed') {
            log.info('Pipeline completed', { recording_id });
            // The pipeline's final stage is SOAP generation — this is the
            // "stepped away while it processed" moment the chime exists for
            // (the manual paths chime in RecordTab / GenerateTab).
            if (settings.state.soap_notification_sound) {
              playSoapCompleteChime();
            }
          } else if (stage === 'draft_retained') {
            log.info('Pipeline stopped: output kept as a conflict draft', { recording_id });
          } else {
            log.error('Pipeline stopped: output could not be preserved', { recording_id });
          }
          recordings.load(); // Refresh recordings list (drafts banner reloads with it)
          // W1 (R4): non-applied terminals must ALSO refresh the draft store
          // (not just the recordings list summaries) so a retained draft or a
          // preservation-failure entry surfaces immediately while the view
          // stays mounted. Never auto-selects / never claims completion.
          if (stage === 'draft_retained' || stage === 'preservation_failed') {
            generatedDrafts
              .load()
              .catch((err) =>
                log.error('Draft-store refresh failed', {
                  recording_id,
                  error: sanitizedErr(err),
                  ...(isTauriError(err) ? { errorKind: err.kind } : {}),
                }),
              );
          }
          // Refresh the currently selected recording whenever its pipeline
          // completes (even if `current` was cleared or replaced by another
          // run), and auto-select only when nothing is selected and this was
          // the current pipeline — never hijack another active patient chart.
          const selectedId = recordings.selectedRecording?.id ?? null;
          const shouldRefreshSelected = stage === 'completed' && selectedId === recording_id;
          const shouldAutoSelect = stage === 'completed' && isCurrent && selectedId === null;
          if (shouldRefreshSelected || shouldAutoSelect) {
            selectRecording(recording_id).catch((err) =>
              log.error('Auto-select after pipeline completion failed', {
                recording_id,
                error: sanitizedErr(err),
                ...(isTauriError(err) ? { errorKind: err.kind } : {}),
              }),
            );
          }
          this.scheduleCleanup(recording_id, 30000);
        }
      },
    );
    if (epoch !== this.initEpoch) {
      progressUnlisten();
      return;
    }
    this.progressUnlisten = progressUnlisten;

    // Listen for scoped granular transcription/diarization/refinement stages.
    const transcriptionStageUnlisten = await listen<{ recordingId: string; stage: string }>(
      'transcription-stage',
      (event) => {
        const { recordingId, stage } = event.payload ?? {};
        if (!recordingId || !stage) return;
        const prior = this.state.active[recordingId];
        if (!prior || prior.stage !== 'transcribing') return;
        if (prior.transcriptionStage === stage) return;
        const updated: PipelineEntry = { ...prior, transcriptionStage: stage };
        const isCurrent = this.state.current?.recordingId === recordingId;
        this.state = {
          ...this.state,
          current: isCurrent ? updated : this.state.current,
          active: { ...this.state.active, [recordingId]: updated },
        };
      },
    );
    if (epoch !== this.initEpoch) {
      transcriptionStageUnlisten();
      this.teardownListeners();
      return;
    }
    this.transcriptionStageUnlisten = transcriptionStageUnlisten;

    // Listen for diarization-skipped warnings from the backend. When
    // diarization was requested but models are missing or inference failed,
    // the STT layer emits this event so the UI can inform the user that
    // speaker labels are absent from the transcript.
    const diarizationWarningUnlisten = await listen<string>(
      'diarization-warning',
      (event) => {
        const recordingId = event.payload;
        const prior = this.state.active[recordingId];
        if (!prior) return; // warning for an unknown recording — ignore
        const warned: PipelineEntry = {
          ...prior,
          warning: 'Speaker identification unavailable — download models in Settings → Audio / STT',
        };
        const isCurrent = this.state.current?.recordingId === recordingId;
        this.state = {
          ...this.state,
          current: isCurrent ? warned : this.state.current,
          active: { ...this.state.active, [recordingId]: warned },
        };
      },
    );
    if (epoch !== this.initEpoch) {
      diarizationWarningUnlisten();
      this.teardownListeners();
      return;
    }
    this.diarizationWarningUnlisten = diarizationWarningUnlisten;

    // B1: diarization was requested AND attempted but errored/panicked
    // mid-run. Distinct from the skipped warning above — the models were
    // present and the run started; the backend logs the failure reason and
    // the transcript degrades to unlabeled text. Surface it as an error,
    // not a "download models" nudge.
    const diarizationFailedUnlisten = await listen<string>(
      'diarization-failed',
      (event) => {
        const recordingId = event.payload;
        const prior = this.state.active[recordingId];
        if (!prior) return; // failure for an unknown recording — ignore
        const failed: PipelineEntry = {
          ...prior,
          warning:
            'Speaker identification failed during transcription — continuing without speaker labels. Check the app logs for the reason.',
        };
        const isCurrent = this.state.current?.recordingId === recordingId;
        this.state = {
          ...this.state,
          current: isCurrent ? failed : this.state.current,
          active: { ...this.state.active, [recordingId]: failed },
        };
      },
    );
    if (epoch !== this.initEpoch) {
      diarizationFailedUnlisten();
      this.teardownListeners();
      return;
    }
    this.diarizationFailedUnlisten = diarizationFailedUnlisten;
  }

  /** Launch the pipeline for a recording. Non-blocking — returns immediately.
   *  Returns `false` if a pipeline is already in flight for `recordingId`
   *  so duplicate clicks cannot clobber the active UI state or hide Cancel. */
  launch(recordingId: string, context?: string, template?: string, patientContext?: PatientContext): boolean {
    if (this.isActive(recordingId)) {
      log.info('Pipeline launch skipped: already in flight', { recordingId });
      return false;
    }

    // If a prior pipeline for this recording id still has a pending cleanup
    // timer, cancel it — otherwise the stale timer could delete this fresh
    // entry once it fires.
    const pending = this.pendingCleanups.get(recordingId);
    if (pending) {
      clearTimeout(pending);
      this.pendingCleanups.delete(recordingId);
    }

    const runId = ++this.nextRunId;
    this.activeRunIds.set(recordingId, runId);

    const startedAt = Date.now();
    const entry: PipelineEntry = {
      recordingId,
      stage: 'transcribing',
      transcriptionStage: null,
      error: null,
      warning: null,
      progress: null,
      startedAt,
      finishedAt: null,
    };
    this.state = {
      ...this.state,
      current: entry,
      active: { ...this.state.active, [recordingId]: entry },
    };

    log.info('Pipeline launched', {
      recordingId,
      hasContext: !!context,
      template: template ?? 'default',
      hasPatientContext: !!patientContext,
    });

    // Fire and forget — progress comes via events
    processRecording(recordingId, context, template, patientContext).catch((err) => {
      // Monotonic run-fencing: if a NEWER launch for this recording replaced
      // the active entry (rapid retry), this stale rejection belongs to the
      // old run and must not clobber or delete the fresh run's entry.
      if (this.activeRunIds.get(recordingId) !== runId) return;
      const prior = this.state.active[recordingId];

      if (err instanceof OfflineCancelled) {
        // User dismissed the offline dialog (cancelled or opened Settings).
        // The dialog has already informed the user; remove the in-flight
        // pipeline entry so the UI returns to its idle state.
        this.activeRunIds.delete(recordingId);
        this.state = {
          ...this.state,
          current: this.state.current?.recordingId === recordingId ? null : this.state.current,
          active: Object.fromEntries(
            Object.entries(this.state.active).filter(([k]) => k !== recordingId),
          ),
        };
        return;
      }
      if (isTauriError(err) && err.kind === 'Cancelled') {
        // User-initiated cancellation: transition cleanly to terminal
        // `cancelled` without overwriting to `failed` or logging an error.
        this.activeRunIds.delete(recordingId);
        log.info('Pipeline cancelled', { recordingId });
        const cancelledEntry: PipelineEntry = {
          recordingId,
          stage: 'cancelled',
          error: null,
          warning: prior?.warning ?? null,
          progress: null,
          startedAt: prior?.startedAt ?? startedAt,
          finishedAt: prior?.finishedAt ?? Date.now(),
        };
        this.state = {
          ...this.state,
          current:
            this.state.current?.recordingId === recordingId
              ? cancelledEntry
              : this.state.current,
          active: { ...this.state.active, [recordingId]: cancelledEntry },
        };
        this.scheduleCleanup(recordingId, 30000);
        return;
      }
      const message = sanitizedErr(err);
      log.error('Pipeline command failed', {
        recordingId,
        error: message,
        ...(isTauriError(err) ? { errorKind: err.kind } : {}),
      });
      const errorEntry: PipelineEntry = {
        recordingId,
        stage: 'failed',
        transcriptionStage: null,
        error: message,
        // Preserve a diarization warning carried on the prior entry (the
        // progress handler does the same).
        warning: prior?.warning ?? null,
        progress: null,
        startedAt: prior?.startedAt ?? startedAt,
        finishedAt: Date.now(),
      };
      this.state = {
        ...this.state,
        current: this.state.current?.recordingId === recordingId ? errorEntry : this.state.current,
        active: { ...this.state.active, [recordingId]: errorEntry },
      };
      this.scheduleCleanup(recordingId, 30000);
    }).finally(() => {
      if (this.activeRunIds.get(recordingId) === runId) {
        this.activeRunIds.delete(recordingId);
      }
    });

    return true;
  }

  /** Clear the current pipeline display (e.g., when starting a new recording). */
  clearCurrent() {
    this.state = { ...this.state, current: null };
  }

  /** Transition a `preservation_failed` entry to `draft_retained` after
   *  `generatedDrafts.retrySaveRecording(recordingId)` succeeds (backend
   *  `retry_preserve_generated_draft` emits no `pipeline-progress` event). */
  markDraftRetained(recordingId: string) {
    const activeEntry = this.state.active[recordingId];
    const currentEntry =
      this.state.current?.recordingId === recordingId ? this.state.current : null;
    const base = activeEntry ?? currentEntry;
    if (!base || base.stage !== 'preservation_failed') return;

    const updated: PipelineEntry = {
      ...base,
      stage: 'draft_retained',
      error: null,
      progress: null,
      finishedAt: base.finishedAt ?? Date.now(),
    };
    this.state = {
      ...this.state,
      current: currentEntry ? updated : this.state.current,
      active: activeEntry
        ? { ...this.state.active, [recordingId]: updated }
        : this.state.active,
    };
  }

  /** Evict in-memory pipeline state and cancel pending cleanup timers for
   *  trashed or permanently purged recordings so RecordTab never offers
   *  actions (Regenerate, Copy, Speed Read, Retry) for deleted recordings. */
  evictRecordings(ids: Iterable<string>): void {
    const idSet = new Set(ids);
    if (idSet.size === 0) return;

    let changedActive = false;
    for (const id of idSet) {
      const pending = this.pendingCleanups.get(id);
      if (pending) {
        clearTimeout(pending);
        this.pendingCleanups.delete(id);
      }
      this.activeRunIds.delete(id);
      if (id in this.state.active) {
        changedActive = true;
      }
    }

    const dropCurrent =
      this.state.current !== null && idSet.has(this.state.current.recordingId);
    if (!changedActive && !dropCurrent) return;

    const nextActive = changedActive
      ? Object.fromEntries(
          Object.entries(this.state.active).filter(([k]) => !idSet.has(k)),
        )
      : this.state.active;
    this.state = {
      ...this.state,
      current: dropCurrent ? null : this.state.current,
      active: nextActive,
    };
  }

  /** Reset the store to its initial state. Primarily useful in tests; also
   *  appropriate for a full user-data wipe. Cancels any pending cleanups. */
  reset() {
    for (const handle of this.pendingCleanups.values()) {
      clearTimeout(handle);
    }
    this.pendingCleanups.clear();
    this.activeRunIds.clear();
    this.state = { current: null, active: {} };
  }

  /** Retry a failed pipeline. */
  retry(recordingId: string, context?: string, template?: string, patientContext?: PatientContext): boolean {
    return this.launch(recordingId, context, template, patientContext);
  }

  /** Signal a running pipeline to cancel at its next stage boundary. */
  async cancel(recordingId: string) {
    try {
      const ok = await cancelPipeline(recordingId);
      log.info('Pipeline cancel requested', { recordingId, found: ok });
    } catch (err) {
      log.error('Pipeline cancel failed', {
        recordingId,
        error: sanitizedErr(err),
        ...(isTauriError(err) ? { errorKind: err.kind } : {}),
      });
    }
  }

  destroy() {
    ++this.initEpoch;
    this.teardownListeners();
    // Cancel any outstanding cleanup timers so they don't fire against a
    // torn-down store.
    for (const handle of this.pendingCleanups.values()) {
      clearTimeout(handle);
    }
    this.pendingCleanups.clear();
    this.activeRunIds.clear();
  }
}

export const pipeline = new PipelineStore();
