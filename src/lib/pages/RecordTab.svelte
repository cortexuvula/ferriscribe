<script module lang="ts">
  // Monotonic encounter sequence shared across RecordTab unmount/remount so a
  // post-stop continuation (auto_generate_soap / silence warning) survives tab
  // switches while still aborting if the user starts a new recording or upload.
  let activeEncounterSeq = 0;
</script>

<script lang="ts">
  import { audio } from '../stores/audio.svelte';
  import { translation } from '../stores/translation.svelte';
  import { settings } from '../stores/settings.svelte';
  import { pipeline } from '../stores/pipeline.svelte';
  import { recordings, selectRecording } from '../stores/recordings.svelte';
  import { generatedDrafts } from '../stores/generatedDrafts.svelte';
  import { importAudioFile, getRecording } from '../api/recordings';
  import type { PatientContext, Recording } from '../types';
  import { checkRecordingAudioLevels } from '../api/audio';
  import { copyWithStatus } from '../utils/clipboard';
  import { formatMinsSecs } from '../utils/format';
  import { clampSidebarWidth } from '../utils/resize';
  import { recordSidebar } from '../stores/recordSidebar.svelte';
  import RecordingHeader from '../components/RecordingHeader.svelte';
  import ConfirmDialog from '../components/ConfirmDialog.svelte';
  import RecordingStateCards from './record/RecordingStateCards.svelte';
  import PipelineStatus from './record/PipelineStatus.svelte';
  import PatientContextSidebar from './record/PatientContextSidebar.svelte';
  import ResizeHandle from './record/ResizeHandle.svelte';
  import { open } from '@tauri-apps/plugin-dialog';
  import { onMount, onDestroy } from 'svelte';
  import { contextTemplates } from '../stores/contextTemplates.svelte';
  import { toasts } from '../stores/toasts.svelte';
  import { playSoapCompleteChime } from '../utils/notificationSound';
  import { rsvp } from '../stores/rsvp.svelte';
  import { buildPatientContext } from '../utils/patient_context';
  import { contextFromMetadata, type ContextFields } from '../utils/recordingContext';
  import { generateSoap } from '../api/generation';
  import { generation } from '../stores/generation.svelte';
  import { latestTokensPerSecond } from '../utils/generationStats';
  import { OfflineCancelled } from '../api/invokeWithOfflineHandling';
  import { useOcr } from '../composables/useOcr.svelte';
  import BackupSetupNudge from '../components/BackupSetupNudge.svelte';
  import { anyOverlayOpen } from '../stores/overlay';
  import { sanitizedErr } from '../utils/sanitizedErr';
  import { isTauriError } from '../types/errors';

  type Props = {
    onopenSettings?: (target: 'models' | 'audio') => void;
  };
  const { onopenSettings = () => {} }: Props = $props();

  // Patient-context text state — owned here because buildPatientContext(...) needs them at pipeline-launch time.
  let contextText = $state('');
  let medicationsText = $state('');
  let allergiesText = $state('');
  let conditionsText = $state('');

  // OCR state: shared composable (same logic as GenerateTab). Transient —
  // cleared on new recording via ocr.clearOcr(), and cancelled on unmount
  // when not handed off to an in-flight post-stop auto-launch.
  let pendingStopHandoff = false;
  const ocr = useOcr({ shouldCancelOnDestroy: () => !pendingStopHandoff });

  /// Maximum context string length. Mirrors the backend MAX_CONTEXT_CHARS.
  const MAX_CONTEXT_CHARS = 50_000;

  // Clear OCR state when the active recording changes to prevent
  // cross-patient PHI leakage (same guard as GenerateTab).
  let lastOcrRecordingId: string | null = null;
  $effect(() => {
    const id = activePipelineRecordingId;
    if (id !== lastOcrRecordingId && lastOcrRecordingId !== null) {
      ocr.clearOcr();
    }
    lastOcrRecordingId = id;
  });

  // Import flow state (declared before ownedEncounterId / hydration $effect).
  let importedRecordingId = $state<string | null>(null);
  let importedFilename = $state<string | null>(null);
  let importing = $state(false);
  let importError = $state<string | null>(null);

  // Track the recording ID the current pipeline status refers to.
  // Derive from the singleton `pipeline.state.current?.recordingId` so
  // unmounting and remounting RecordTab across tab switches preserves
  // PipelineStatus (active progress, Cancel, SOAP actions, Retry, and
  // Retry Save Draft).
  let localPipelineRecordingId = $state<string | null>(null);
  const activePipelineRecordingId = $derived(
    pipeline.state.current?.recordingId ?? localPipelineRecordingId,
  );

  // The encounter currently owned by RecordTab (independent of whatever
  // historical chart is selected in RecordingsTab). When non-null, RecordTab
  // MUST NOT hydrate patient context from a different `recordings.selectedRecording`.
  const ownedEncounterId = $derived(
    activePipelineRecordingId ?? audio.state.lastRecordingId ?? importedRecordingId ?? null,
  );

  // Repopulate context fields from recording history ONLY for the recording
  // RecordTab actually owns (or `recordings.selectedRecording` when idle with
  // no owned encounter). Prevents cross-patient PHI bleed when Patient A is
  // selected in Recordings while RecordTab owns Patient B across tab switches.
  let lastContextRecordingId: string | null = null;
  let hydratedFromRecordingId: string | null = null;
  let hydratedSnapshot: ContextFields | null = null;
  let encounterEpoch = 0;
  let destroyed = false;

  function applyHydratedFields(recordingId: string | null, metadata: Recording['metadata'] | null | undefined) {
    const fields = contextFromMetadata(metadata);
    contextText = fields.contextText;
    medicationsText = fields.medicationsText;
    allergiesText = fields.allergiesText;
    conditionsText = fields.conditionsText;
    const hasHydratedContent =
      fields.contextText !== '' ||
      fields.medicationsText !== '' ||
      fields.allergiesText !== '' ||
      fields.conditionsText !== '';
    hydratedFromRecordingId = recordingId && hasHydratedContent ? recordingId : null;
    hydratedSnapshot = hasHydratedContent ? { ...fields } : null;
  }

  $effect(() => {
    const ownedId = ownedEncounterId;
    const selectedRec = recordings.selectedRecording;
    const liveCapturing = audio.state.state === 'recording' || audio.state.state === 'paused';

    // Case 1: Live capture in progress — never overwrite user-entered notes
    // with another patient's selectedRecording metadata.
    if (liveCapturing) {
      if (hydratedFromRecordingId !== null && hydratedFromRecordingId !== ownedId) {
        clearHydratedContextFields();
      }
      if (ownedId !== null) {
        lastContextRecordingId = ownedId;
      }
      return;
    }

    // Case 2: RecordTab owns a stopped/imported/pipeline encounter — hydrate
    // strictly from THAT encounter's own recording, never from a different
    // `recordings.selectedRecording`.
    if (ownedId !== null) {
      if (ownedId === lastContextRecordingId) return;
      if (lastContextRecordingId !== null) {
        encounterEpoch += 1;
      }
      lastContextRecordingId = ownedId;
      if (selectedRec && selectedRec.id === ownedId) {
        applyHydratedFields(ownedId, selectedRec.metadata);
        return;
      }
      // Clear any foreign hydrated fields synchronously before fetching the
      // owned recording's own metadata so another patient's PHI never lingers.
      if (hydratedFromRecordingId !== null && hydratedFromRecordingId !== ownedId) {
        clearHydratedContextFields();
      }
      let cancelled = false;
      void getRecording(ownedId)
        .then((rec) => {
          if (cancelled || destroyed || lastContextRecordingId !== ownedId || !rec || rec.id !== ownedId) {
            return;
          }
          // Only hydrate if the clinician hasn't already typed new encounter text.
          if (
            contextText === '' &&
            medicationsText === '' &&
            allergiesText === '' &&
            conditionsText === ''
          ) {
            applyHydratedFields(ownedId, rec.metadata);
          }
        })
        .catch(() => {
          // Brand-new or unreadable encounter: keep fields clear rather than
          // falling back to another patient's selectedRecording.
        });
      return () => {
        cancelled = true;
      };
    }

    // Case 3: Idle with no owned encounter — hydrate from selectedRecording
    // for parity with GenerateTab.
    const currentId = selectedRec?.id ?? null;
    if (currentId === lastContextRecordingId) return;
    if (lastContextRecordingId !== null) {
      encounterEpoch += 1;
    }
    lastContextRecordingId = currentId;
    applyHydratedFields(currentId, selectedRec?.metadata);
  });

  // Sidebar UI state — synced with the persisted recordSidebar store.
  let sidebarOpen = $state(true);
  let sidebarWidth = $state(360);

  // Sync local state from the persisted recordSidebar rune store.
  $effect(() => {
    sidebarOpen = recordSidebar.open;
    sidebarWidth = recordSidebar.width;
  });

  function toggleSidebar() {
    recordSidebar.setOpen(!sidebarOpen);
  }

  function onSidebarResize(delta: number) {
    // Negative delta (drag handle left) = sidebar widens. The handle sits
    // to the LEFT of the sidebar, so dragging right narrows it.
    const next = clampSidebarWidth(
      sidebarWidth - delta,
      window.innerWidth,
      recordSidebar.MIN_WIDTH,
      recordSidebar.MAX_WIDTH,
      320,
    );
    sidebarWidth = next;
  }

  function onSidebarResizeEnd() {
    recordSidebar.setWidth(sidebarWidth);
  }

  // Re-clamp the sidebar width when the window resizes so the main area
  // always retains at least 320px. Persisted width stays untouched.
  $effect(() => {
    function handler() {
      const next = clampSidebarWidth(
        sidebarWidth,
        window.innerWidth,
        recordSidebar.MIN_WIDTH,
        recordSidebar.MAX_WIDTH,
        320,
      );
      if (next !== sidebarWidth) {
        sidebarWidth = next;
      }
    }
    window.addEventListener('resize', handler);
    return () => window.removeEventListener('resize', handler);
  });

  onMount(() => {
    contextTemplates.load();
    window.addEventListener('keydown', handleGlobalKeydown);
  });

  onDestroy(() => {
    destroyed = true;
    encounterEpoch += 1;
    window.removeEventListener('keydown', handleGlobalKeydown);
  });

  // SOAP note text for ICD code extraction — fetched when pipeline completes
  let soapNoteText = $state<string | null>(null);

  // Recording metadata for the same fetch — carries the structured
  // `icd_codes` (new-format recordings keep the note body code-free).
  let pipelineMetadata = $state<Recording['metadata'] | null>(null);

  // Throughput of the most recent AI generation for the pipeline's recording
  // (from metadata.generation_stats), shown next to the elapsed time in
  // PipelineStatus. Refreshed on pipeline completion and after Regenerate.
  let pipelineTokensPerSecond = $state<number | null>(null);

  // Fetch SOAP note when pipeline completes
  $effect(() => {
    const current = pipeline.state.current;
    const rid = activePipelineRecordingId;
    if (current?.stage === 'completed' && rid) {
      let cancelled = false;
      getRecording(rid).then((rec) => {
        if (cancelled) return;
        soapNoteText = rec?.soap_note ?? null;
        pipelineMetadata = rec?.metadata ?? null;
        pipelineTokensPerSecond = rec ? latestTokensPerSecond(rec.metadata) : null;
      }).catch(() => {
        if (cancelled) return;
        soapNoteText = null;
        pipelineMetadata = null;
        pipelineTokensPerSecond = null;
      });
      return () => {
        cancelled = true;
      };
    } else {
      soapNoteText = null;
      pipelineMetadata = null;
      pipelineTokensPerSecond = null;
    }
  });

  // Silent-recording warning dialog state
  let silenceDialogOpen = $state(false);
  let silenceDialogRecordingId = $state<string | null>(null);
  let silenceDialogMessage = $state('');
  let silenceDialogContext: { context?: string; patientContext?: PatientContext } | null = null;

  function clearAllContextFields() {
    // Both the freeform "Notes" box and the structured Patient Context
    // fields (medications / allergies / conditions) are tied to the
    // current encounter — fresh encounter, fresh form.
    contextText = '';
    medicationsText = '';
    allergiesText = '';
    conditionsText = '';
    hydratedFromRecordingId = null;
    hydratedSnapshot = null;
    ocr.clearOcr();
  }

  /** Clear any sidebar fields still carrying clinical context hydrated from a
   *  previously-selected recording, while preserving fields the clinician
   *  explicitly typed for a new upload. Prevents cross-patient PHI bleed when
   *  uploading audio after viewing another patient's chart. */
  function clearHydratedContextFields() {
    if (hydratedFromRecordingId === null || hydratedSnapshot === null) return;
    if (contextText === hydratedSnapshot.contextText) contextText = '';
    if (medicationsText === hydratedSnapshot.medicationsText) medicationsText = '';
    if (allergiesText === hydratedSnapshot.allergiesText) allergiesText = '';
    if (conditionsText === hydratedSnapshot.conditionsText) conditionsText = '';
    hydratedFromRecordingId = null;
    hydratedSnapshot = null;
  }

  /** Defense-in-depth guard: before submitting context to Process, Retry, or
   *  Regenerate for `targetRecordingId`, strip any sidebar fields still
   *  carrying clinical history hydrated from a different recording. */
  function guardAgainstForeignHydratedContext(targetRecordingId: string) {
    if (hydratedFromRecordingId !== null && hydratedFromRecordingId !== targetRecordingId) {
      clearHydratedContextFields();
    }
  }

  type PipelineContextResult =
    | { ok: true; context: string | undefined }
    | { ok: false };

  /** Combine notes + OCR text into the pipeline context string. Returns
   *  `{ ok: false }` when the combined text exceeds `MAX_CONTEXT_CHARS` so
   *  callers abort cleanly instead of launching with silently dropped notes. */
  function combinePipelineContext(notesText: string, ocrText: string): PipelineContextResult {
    const combined = [notesText.trim(), ocrText.trim()]
      .filter(Boolean)
      .join('\n\n') || undefined;
    if (combined && combined.length > MAX_CONTEXT_CHARS) {
      toasts.error(
        `Supporting context is ${combined.length.toLocaleString()} characters (max ${MAX_CONTEXT_CHARS.toLocaleString()}). Please trim the OCR preview or notes.`,
      );
      return { ok: false };
    }
    return { ok: true, context: combined };
  }

  function buildPipelineContext(): PipelineContextResult {
    return combinePipelineContext(contextText, ocr.ocrTextDisplay);
  }

  /** Wait for in-flight OCR to finish (up to 60s) so its text is included
   *  in the pipeline context. Prevents the race where recording stops while
   *  OCR chips are still in 'loading' status. Shows a toast so the user
   *  knows why the pipeline hasn't started yet. */
  async function waitForOcrSettled(epochAtStart: number): Promise<void> {
    if (!ocr.ocrLoading) return;
    toasts.add({
      message: 'Waiting for document OCR to complete before processing…',
      type: 'success',
      autoDismiss: true,
    });
    const deadline = Date.now() + 60_000;
    while (ocr.ocrLoading && Date.now() < deadline && !destroyed && epochAtStart === encounterEpoch) {
      await new Promise((r) => setTimeout(r, 200));
    }
  }

  function handleStartRecording() {
    // Do not wipe patient context/OCR if an audio transition or Translate-tab
    // microphone capture is already in flight (shared capture slot).
    if (audio.busy || translation.captureActive) return;
    activeEncounterSeq += 1;
    encounterEpoch += 1;
    processLaunchSeq += 1;
    processLaunching = false;
    clearAllContextFields();
    importedRecordingId = null;
    importedFilename = null;
    importError = null;
    localPipelineRecordingId = null;
    pipeline.clearCurrent();
    audio.startRecording();
  }

  function handleNewRecording() {
    // Never reset audio store or wipe encounter state while a start/stop/cancel
    // is still resolving on the backend — otherwise the in-flight stop can
    // reconcile its recording ID onto the freshly-reset state and launch with
    // wiped context.
    if (audio.busy) return;
    activeEncounterSeq += 1;
    encounterEpoch += 1;
    processLaunchSeq += 1;
    processLaunching = false;
    clearAllContextFields();
    importedRecordingId = null;
    importedFilename = null;
    importError = null;
    localPipelineRecordingId = null;
    pipeline.clearCurrent();
    audio.reset();
  }

  /** Silence info driving the post-stop dialog — the capture watchdog's
   *  verdict when available (signal span, stream errors, no file re-read),
   *  falling back to the WAV-reading check for imported recordings. */
  interface SilenceInfo {
    rms: number;
    is_silent: boolean;
    signal_secs: number | null;
    duration_secs: number | null;
    stream_error: string | null;
    write_error: string | null;
  }

  async function resolveSilenceInfo(recordingId: string): Promise<SilenceInfo | null> {
    const verdict = audio.state.lastRecordingHealth;
    // Match on the verdict's OWN id, not just lastRecordingId — during the
    // optimistic stop window lastRecordingId already points at the new
    // recording while the verdict (if any) still belongs to the previous
    // one. startRecording clears the verdict; this guard is belt-and-braces.
    if (verdict && verdict.recording_id === recordingId) {
      return {
        rms: verdict.rms,
        is_silent: verdict.is_silent,
        signal_secs: verdict.signal_secs,
        duration_secs: verdict.duration_secs,
        stream_error: verdict.stream_error,
        write_error: verdict.write_error,
      };
    }
    try {
      const levels = await checkRecordingAudioLevels(recordingId);
      return {
        rms: levels.rms,
        is_silent: levels.is_silent,
        signal_secs: null,
        duration_secs: null,
        stream_error: null,
        write_error: null,
      };
    } catch (_e) {
      // If the silence check itself fails, don't block the pipeline.
      return null;
    }
  }

  function describeSilence(info: SilenceInfo): string {
    const rmsDb = info.rms > 0 ? 20 * Math.log10(info.rms) : -Infinity;
    const formatted = isFinite(rmsDb) ? `${rmsDb.toFixed(1)} dBFS` : 'digital silence';
    const write = info.write_error
      ? `The recording could not be written to disk (${info.write_error}). `
      : '';
    const stream = info.stream_error
      ? `The microphone reported an error mid-recording (${info.stream_error}). `
      : '';
    const signal =
      info.signal_secs !== null && info.signal_secs < 1
        ? `Only ${info.signal_secs.toFixed(1)}s of signal was detected${
            info.duration_secs != null && info.duration_secs >= 1
              ? ` in a ${formatMinsSecs(info.duration_secs)} recording`
              : ''
          }. `
        : '';
    return (
      `${write}${stream}${signal}The recording appears to contain no usable audio (${formatted}). ` +
      "Your microphone or audio routing likely isn't capturing sound — " +
      'processing this file will probably produce an unreliable transcript.'
    );
  }

  function openSilenceDialog(recordingId: string, info: SilenceInfo) {
    silenceDialogRecordingId = recordingId;
    silenceDialogMessage = describeSilence(info);
    silenceDialogOpen = true;
  }

  /** Re-entry guard for pipeline launch: maybeLaunchPipeline can park for up
   *  to 60 s (OCR settle) before pipeline.launch swaps the view — without this,
   *  auto-SOAP stop or extra Process clicks during that window double-invoke
   *  process_recording (duplicate transcription + SOAP). */
  let processLaunching = $state(false);
  let processLaunchSeq = 0;

  async function maybeLaunchPipeline(recordingId: string) {
    if (processLaunching) return;
    processLaunching = true;
    const launchSeq = ++processLaunchSeq;
    try {
      // Never submit clinical context hydrated from a different patient.
      guardAgainstForeignHydratedContext(recordingId);
      // Snapshot encounter context and epoch BEFORE awaiting OCR settle or
      // silence checks so switching recordings, starting a new recording, or
      // unmounting during the wait can never attach another patient's context
      // or launch a stale encounter.
      const epochAtStart = encounterEpoch;
      const snapNotesText = contextText;
      const snapPatientContext = buildPatientContext(medicationsText, allergiesText, conditionsText);

      // Wait for any in-flight OCR to finish so its text is included.
      await waitForOcrSettled(epochAtStart);
      if (destroyed || epochAtStart !== encounterEpoch) return;

      const info = await resolveSilenceInfo(recordingId);
      if (destroyed || epochAtStart !== encounterEpoch) return;

      const ctxResult = combinePipelineContext(snapNotesText, ocr.ocrTextDisplay);
      if (!ctxResult.ok) return;
      if (info?.is_silent) {
        silenceDialogContext = { context: ctxResult.context, patientContext: snapPatientContext };
        openSilenceDialog(recordingId, info);
        return;
      }
      pipeline.launch(recordingId, ctxResult.context, undefined, snapPatientContext);
    } finally {
      if (launchSeq === processLaunchSeq) {
        processLaunching = false;
      }
    }
  }

  async function warnIfSilent(recordingId: string) {
    const epochAtStart = encounterEpoch;
    const snapNotesText = contextText;
    const snapPatientContext = buildPatientContext(medicationsText, allergiesText, conditionsText);
    const info = await resolveSilenceInfo(recordingId);
    if (destroyed || epochAtStart !== encounterEpoch) return;
    if (info?.is_silent) {
      const ctxResult = combinePipelineContext(snapNotesText, ocr.ocrTextDisplay);
      if (!ctxResult.ok) return;
      silenceDialogContext = {
        context: ctxResult.context,
        patientContext: snapPatientContext,
      };
      openSilenceDialog(recordingId, info);
    }
  }

  function confirmSilentProcess() {
    const id = silenceDialogRecordingId;
    const snap = silenceDialogContext;
    silenceDialogOpen = false;
    silenceDialogRecordingId = null;
    silenceDialogContext = null;
    if (id) {
      let context: string | undefined;
      if (snap) {
        context = snap.context;
      } else {
        const ctxResult = buildPipelineContext();
        if (!ctxResult.ok) return;
        context = ctxResult.context;
      }
      localPipelineRecordingId = id;
      pipeline.launch(
        id,
        context,
        undefined,
        snap ? snap.patientContext : buildPatientContext(medicationsText, allergiesText, conditionsText),
      );
    }
  }

  function dismissSilenceDialog() {
    silenceDialogOpen = false;
    silenceDialogRecordingId = null;
    silenceDialogContext = null;
  }

  function handleStopRecording() {
    const stopEpoch = encounterEpoch;
    const stopSeq = activeEncounterSeq;
    const snapNotesText = contextText;
    const snapMedicationsText = medicationsText;
    const snapAllergiesText = allergiesText;
    const snapConditionsText = conditionsText;
    const snapOcrText = ocr.ocrTextDisplay;
    const snapPatientContext = buildPatientContext(snapMedicationsText, snapAllergiesText, snapConditionsText);
    const snapAutoGenerate = settings.state.auto_generate_soap;
    const snapHydratedFrom = hydratedFromRecordingId;
    const snapHydratedSnapshot = hydratedSnapshot ? { ...hydratedSnapshot } : null;
    pendingStopHandoff = snapAutoGenerate;

    audio.stop().then(async (recordingId) => {
      pendingStopHandoff = false;
      // The backend inserts the recording row during stop — a failed stop
      // means no row exists, and the stale lastRecordingId must not drive
      // the pipeline (it would target a nonexistent recording). Also bail if
      // the user explicitly started a new recording or upload mid-stop.
      if (!recordingId || stopSeq !== activeEncounterSeq) return;

      if (!destroyed && stopEpoch === encounterEpoch) {
        localPipelineRecordingId = recordingId;
        if (snapAutoGenerate) {
          void maybeLaunchPipeline(recordingId);
        } else {
          void warnIfSilent(recordingId);
        }
        return;
      }

      // RecordTab unmounted mid-stop (e.g. clinician switched tabs during the
      // optimistic stop drain/encrypt window): still complete auto_generate_soap
      // and silence detection using the context snapshot captured at Stop so
      // neither post-action is silently dropped.
      let safeNotesText = snapNotesText;
      let safePatientContext = snapPatientContext;
      if (snapHydratedFrom !== null && snapHydratedFrom !== recordingId && snapHydratedSnapshot) {
        if (safeNotesText === snapHydratedSnapshot.contextText) safeNotesText = '';
        safePatientContext = buildPatientContext(
          snapMedicationsText === snapHydratedSnapshot.medicationsText ? '' : snapMedicationsText,
          snapAllergiesText === snapHydratedSnapshot.allergiesText ? '' : snapAllergiesText,
          snapConditionsText === snapHydratedSnapshot.conditionsText ? '' : snapConditionsText,
        );
      }
      const info = await resolveSilenceInfo(recordingId);
      if (stopSeq !== activeEncounterSeq) return;
      if (info?.is_silent) {
        toasts.add({
          message:
            'Silent recording detected — check your microphone or audio routing before processing.',
          type: 'error',
          recordingId,
          autoDismiss: false,
        });
        return;
      }
      if (snapAutoGenerate) {
        const ctxResult = combinePipelineContext(safeNotesText, snapOcrText);
        if (!ctxResult.ok) return;
        pipeline.launch(recordingId, ctxResult.context, undefined, safePatientContext);
      }
    });
  }

  function handleProcessRecording() {
    if (processLaunching) return;
    // A start/stop/cancel still resolving on the backend: the row may not
    // exist yet (stop inserts it) — processing now would fail with
    // "recording not found" while the UI claims it was saved.
    if (audio.busy) return;
    const recordingId = audio.state.lastRecordingId ?? importedRecordingId;
    if (!recordingId) return;
    guardAgainstForeignHydratedContext(recordingId);
    localPipelineRecordingId = recordingId;
    void maybeLaunchPipeline(recordingId);
  }

  function handleRetry() {
    const rid = activePipelineRecordingId;
    if (!rid) return;
    guardAgainstForeignHydratedContext(rid);
    const ctxResult = buildPipelineContext();
    if (!ctxResult.ok) return;
    pipeline.retry(rid, ctxResult.context, undefined, buildPatientContext(medicationsText, allergiesText, conditionsText));
  }

  // W1 (R6): a preservation_failed "Retry Save Draft" persists the held
  // output WITHOUT re-running inference/full pipeline. It routes to the same
  // retry-preserve command the drafts banner uses, for the draft matching the
  // pipeline's recording.
  let retryingSave = $state(false);
  async function handleRetrySave() {
    if (retryingSave) return;
    const rid = activePipelineRecordingId;
    if (!rid) {
      toasts.error('No unsaved pipeline recording is available. Nothing was saved.');
      return;
    }
    retryingSave = true;
    try {
      const saved = await generatedDrafts.retrySaveRecording(rid);
      if (saved) {
        pipeline.markDraftRetained?.(rid);
      }
    } finally {
      if (!destroyed) retryingSave = false;
    }
  }

  // Regenerate the SOAP note using the current Patient Context, without
  // re-running transcription. Reuses the stored transcript; overwrites the
  // existing SOAP note. Lets the clinician update patient context after the
  // initial pipeline run and fold it into a fresh note.
  let regenerating = $state(false);
  const regenerateProgress = $derived(
    regenerating &&
      activePipelineRecordingId !== null &&
      generation.state.generating === 'soap' &&
      generation.state.generatingRecordingId === activePipelineRecordingId
      ? generation.state.progress
      : null,
  );
  const regenerateCancelling = $derived(
    regenerating &&
      activePipelineRecordingId !== null &&
      generation.state.generatingRecordingId === activePipelineRecordingId &&
      Boolean(generation.state.cancelling),
  );

  async function handleCancelRegenerate() {
    try {
      await generation.cancel();
    } catch (e) {
      toasts.error(`Failed to cancel regeneration: ${sanitizedErr(e)}`);
    }
  }

  async function handleRegenerateSoap() {
    const rid = activePipelineRecordingId;
    if (
      !rid ||
      regenerating ||
      generation.state.generating ||
      pipeline.isActive?.(rid) ||
      pipeline.state.current?.stage !== 'completed'
    ) {
      return;
    }
    guardAgainstForeignHydratedContext(rid);
    const ctxResult = buildPipelineContext();
    if (!ctxResult.ok) return;
    regenerating = true;
    const runId = generation.startGenerating('soap', rid);
    try {
      const pc = buildPatientContext(medicationsText, allergiesText, conditionsText);
      const outcome = await generateSoap(rid, undefined, ctxResult.context, pc);
      generation.finish(runId);
      try {
        await recordings.load();
      } catch (loadErr) {
        console.error('Failed to reload recordings after SOAP regeneration:', sanitizedErr(loadErr));
      }
      // W1 (R4): truthful outcome — success toast and chime ONLY for an
      // applied note. A retained draft / preservation failure must never
      // claim success or fire the completion chime.
      if (outcome.outcome === 'applied') {
        if (recordings.selectedRecording?.id === rid) {
          try {
            await selectRecording(rid);
          } catch (selectErr) {
            console.error(
              'Failed to refresh selected recording after SOAP regeneration:',
              sanitizedErr(selectErr),
            );
          }
        }
        try {
          const rec = await getRecording(rid);
          if (!destroyed && activePipelineRecordingId === rid) {
            soapNoteText = rec?.soap_note ?? null;
            pipelineMetadata = rec?.metadata ?? null;
            pipelineTokensPerSecond = rec ? latestTokensPerSecond(rec.metadata) : null;
          }
        } catch (refreshErr) {
          // Generation already applied and finished — keep any preview-fetch
          // error isolated from GenerationStore.
          console.error('Failed to refresh regenerated SOAP note:', sanitizedErr(refreshErr));
        }
        toasts.success('SOAP note generated');
        if (settings.state.soap_notification_sound) {
          playSoapCompleteChime();
        }
      } else if (outcome.outcome === 'draft_retained') {
        toasts.error(
          'Your edits were kept — the generated note was not applied and was saved as an encrypted draft for review.',
        );
      } else {
        toasts.error(
          'The generated note could not be saved and is held in this session — use Retry Save Draft to keep it.',
        );
      }
    } catch (e) {
      generation.finish(runId);
      if (e instanceof OfflineCancelled) {
        return;
      }
      if (isTauriError(e) && e.kind === 'Cancelled') {
        return;
      }
      toasts.error(`Failed to regenerate SOAP note: ${sanitizedErr(e)}`);
    } finally {
      if (!destroyed) regenerating = false;
    }
  }

  function handleCancelPipeline() {
    const rid = activePipelineRecordingId;
    if (!rid) return;
    pipeline.cancel(rid);
  }

  let uploadPicking = false;

  function isLiveRecordingActive(): boolean {
    return (
      audio.busy ||
      audio.state.state === 'recording' ||
      audio.state.state === 'paused'
    );
  }

  async function handleUploadAudio() {
    if (uploadPicking || importing || isLiveRecordingActive()) return;
    uploadPicking = true;
    importError = null;
    const epochAtStart = encounterEpoch;
    try {
      // Do NOT clear context here — the user typed these meds/conditions FOR
      // this uploaded encounter. Clearing was a bug (handleUploadAudio ran
      // before the file picker, wiping fields that maybeLaunchPipeline then
      // read as empty → SOAP got no patient_context). A fresh recording has
      // empty metadata, so the selectedRecording effect below leaves the
      // current fields in place for the current encounter.
      const selected = await open({
        multiple: false,
        filters: [
          { name: 'Audio Files', extensions: ['wav', 'mp3', 'ogg', 'flac', 'm4a', 'aac', 'wma', 'webm'] },
        ],
      });
      if (!selected || destroyed || epochAtStart !== encounterEpoch || isLiveRecordingActive()) {
        return;
      }

      // Clear any context hydrated from a previously-selected historical
      // recording so Patient A's meds/allergies/conditions/notes are never
      // silently attached to Patient B's uploaded encounter, while keeping
      // fields the clinician explicitly typed for this upload.
      clearHydratedContextFields();

      importing = true;
      const filePath = typeof selected === 'string' ? selected : selected;
      const recordingId = await importAudioFile(filePath);
      if (destroyed || epochAtStart !== encounterEpoch || isLiveRecordingActive()) {
        void recordings.load().catch(() => {});
        return;
      }
      importedRecordingId = recordingId;
      importedFilename = filePath.split('/').pop()?.split('\\').pop() ?? 'audio file';
      lastContextRecordingId = recordingId;
      await recordings.load();
      if (destroyed || epochAtStart !== encounterEpoch || isLiveRecordingActive()) {
        return;
      }

      // Always launch — upload doesn't respect settings.state.auto_generate_soap (live recording still does).
      activeEncounterSeq += 1;
      encounterEpoch += 1;
      processLaunchSeq += 1;
      processLaunching = false;
      localPipelineRecordingId = recordingId;
      void maybeLaunchPipeline(recordingId);
    } catch (e) {
      if (!destroyed && epochAtStart === encounterEpoch && !isLiveRecordingActive()) {
        importError = sanitizedErr(e) || 'Import failed';
      }
    } finally {
      uploadPicking = false;
      importing = false;
    }
  }

  let copyStatus = $state<'idle' | 'copying' | 'copied'>('idle');

  async function handleCopySoap() {
    if (copyStatus !== 'idle') return;
    const rid = activePipelineRecordingId;
    if (!rid) return;
    await copyWithStatus({
      setStatus: (s) => (copyStatus = s),
      getText: async () => {
        const rec = await getRecording(rid);
        return rec?.soap_note ?? undefined;
      },
      onError: (e) => toasts.error(`Failed to copy SOAP note: ${sanitizedErr(e)}`),
    });
  }

  async function handleSpeedRead() {
    const rid = activePipelineRecordingId;
    if (!rid) return;
    try {
      const rec = await getRecording(rid);
      if (rec?.soap_note) {
        rsvp.openSoap(rec.soap_note);
      } else {
        toasts.error('No SOAP note to read yet.');
      }
    } catch (e) {
      console.error('Failed to open speed reader:', sanitizedErr(e));
      toasts.error(`Failed to open speed reader: ${sanitizedErr(e)}`);
    }
  }

  // Global keyboard shortcuts for the Record tab.
  //   Space      — toggle record/stop
  //   Cmd+Enter  — generate (regenerate) SOAP for the selected recording
  // Both bail out when the user is typing in an input, textarea, or
  // contenteditable element so the shortcuts don't hijack normal text entry.
  function handleGlobalKeydown(e: KeyboardEvent) {
    // Ignore auto-repeated keydown events so holding Space never oscillates
    // recording state.
    if (e.repeat) return;
    // Stand down while ANY overlay is open (settings modal, confirm
    // dialog, manager dialogs, RSVP reader): a stray Space here would
    // otherwise start a hidden recording AND wipe the typed patient
    // context via handleStartRecording's clearAllContextFields().
    if (anyOverlayOpen()) return;

    const target = e.target as HTMLElement | null;
    if (
      target &&
      (target.tagName === 'INPUT' ||
        target.tagName === 'TEXTAREA' ||
        target.tagName === 'BUTTON' ||
        target.tagName === 'SELECT' ||
        target.tagName === 'SUMMARY' ||
        target.tagName === 'A' ||
        target.isContentEditable)
    ) {
      // Focused interactive control: Space has native meaning (activate
      // the button / open the select) — don't hijack it as record-toggle.
      return;
    }

    // Space — toggle record/stop.
    // Ignore OS shortcuts with modifier keys (Ctrl+Space, Alt+Space, Cmd+Space).
    // recording/paused -> stop; idle/stopped -> start a fresh recording
    // (blocked while a pipeline is in flight so Space never hides progress/Cancel).
    if (e.code === 'Space') {
      if (e.metaKey || e.ctrlKey || e.altKey) return;
      if (audio.state.state === 'recording' || audio.state.state === 'paused') {
        e.preventDefault();
        handleStopRecording();
      } else {
        const stage = pipeline.state.current?.stage;
        if (stage !== 'transcribing' && stage !== 'generating_soap') {
          e.preventDefault();
          handleStartRecording();
        }
      }
      return;
    }

    // Cmd+Enter (Mac) or Ctrl+Enter — regenerate the SOAP note for the
    // selected recording. handleRegenerateSoap already no-ops when there's
    // no recording or a regeneration is in flight.
    if ((e.metaKey || e.ctrlKey) && e.code === 'Enter') {
      e.preventDefault();
      handleRegenerateSoap();
    }
  }
</script>

<div class="record-tab">
  <BackupSetupNudge />

  <RecordingHeader
    {onopenSettings}
    onStart={handleStartRecording}
    onStop={handleStopRecording}
    onNewRecording={handleNewRecording}
  />

  <div class="record-body">
    <div class="record-main">
      {#if pipeline.state.current && activePipelineRecordingId}
        <PipelineStatus
          bind:copyStatus
          soapNoteText={soapNoteText}
          metadata={pipelineMetadata}
          tokensPerSecond={pipelineTokensPerSecond}
          {regenerating}
          {regenerateProgress}
          {regenerateCancelling}
          {retryingSave}
          onCancel={handleCancelPipeline}
          onCancelRegenerate={handleCancelRegenerate}
          onRetry={handleRetry}
          onRetrySave={handleRetrySave}
          onCopySoap={handleCopySoap}
          onSpeedRead={handleSpeedRead}
          onRegenerate={handleRegenerateSoap}
          onNewEncounter={handleNewRecording}
        />
      {:else}
        <RecordingStateCards
          {importedRecordingId}
          {importedFilename}
          {importing}
          {importError}
          {processLaunching}
          onProcessRecording={handleProcessRecording}
          onUploadAudio={handleUploadAudio}
        />
      {/if}
    </div>

    {#if sidebarOpen}
      <ResizeHandle onResize={onSidebarResize} onResizeEnd={onSidebarResizeEnd} />
    {/if}

    <PatientContextSidebar
      bind:contextText
      bind:medicationsText
      bind:allergiesText
      bind:conditionsText
      open={sidebarOpen}
      width={sidebarWidth}
      onToggle={toggleSidebar}
      ocrFiles={ocr.ocrFiles}
      ocrText={ocr.ocrTextDisplay}
      ocrLoading={ocr.ocrLoading}
      onOcrFilesSelected={ocr.handleOcrFilesSelected}
      onOcrTextChange={ocr.handleOcrTextChange}
      onRemoveOcrFile={ocr.handleRemoveOcrFile}
    />
  </div>
</div>

<ConfirmDialog
  open={silenceDialogOpen}
  title="Silent recording detected"
  message={silenceDialogMessage}
  confirmLabel="Process anyway"
  cancelLabel="Cancel"
  danger
  onConfirm={confirmSilentProcess}
  onCancel={dismissSilenceDialog}
/>

<style>
  .record-tab {
    flex: 1;
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }

  .record-body {
    flex: 1;
    display: flex;
    min-height: 0;
    overflow: hidden;
  }

  .record-main {
    flex: 1;
    min-width: 320px;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 32px;
    overflow: auto;
  }

  @media (max-width: 700px) {
    .record-body {
      flex-direction: column;
      overflow-y: auto;
      overflow-x: hidden;
    }

    .record-main {
      min-width: 0;
      width: 100%;
      flex: 1 0 auto;
      padding: 16px;
      overflow: visible;
    }

    .record-body > :global(.resize-handle) {
      display: none;
    }
  }
</style>
