<script lang="ts">
  import { audio } from '../stores/audio.svelte';
  import { settings } from '../stores/settings.svelte';
  import { pipeline } from '../stores/pipeline.svelte';
  import { recordings } from '../stores/recordings.svelte';
  import { generatedDrafts } from '../stores/generatedDrafts.svelte';
  import { importAudioFile, getRecording } from '../api/recordings';
  import type { Recording } from '../types';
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
  import { contextFromMetadata } from '../utils/recordingContext';
  import { generateSoap } from '../api/generation';
  import { generation } from '../stores/generation.svelte';
  import { latestTokensPerSecond } from '../utils/generationStats';
  import { OfflineCancelled } from '../api/invokeWithOfflineHandling';
  import { useOcr } from '../composables/useOcr.svelte';
  import { getBackupStatus, isProtected } from '../api/backup';
  import { settingsNav } from '../stores/settingsNav.svelte';
  import { anyOverlayOpen } from '../stores/overlay';
  import { sanitizedErr } from '../utils/sanitizedErr';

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
  // cleared on new recording via ocr.clearOcr().
  const ocr = useOcr();

  /// Maximum context string length. Mirrors the backend MAX_CONTEXT_CHARS.
  const MAX_CONTEXT_CHARS = 50_000;

  // Clear OCR state when the active recording changes to prevent
  // cross-patient PHI leakage (same guard as GenerateTab).
  let lastOcrRecordingId: string | null = null;
  $effect(() => {
    const id = pipelineRecordingId;
    if (id !== lastOcrRecordingId && lastOcrRecordingId !== null) {
      ocr.clearOcr();
    }
    lastOcrRecordingId = id;
  });

  // Repopulate context fields from recording history when the user selects a
  // different recording in the list — parity with GenerateTab. Without this,
  // the Record tab's context fields were ephemeral (never loaded from saved
  // metadata), so switching patients left the previous patient's meds visible
  // and the upload-wipe bug had no self-healing path. The id-guard prevents
  // the store refresh that follows generation from clobbering user edits.
  let lastContextRecordingId: string | null = null;
  $effect(() => {
    const rec = recordings.selectedRecording;
    const currentId = rec?.id ?? null;
    if (currentId === lastContextRecordingId) return;
    lastContextRecordingId = currentId;
    const fields = contextFromMetadata(rec?.metadata);
    contextText = fields.contextText;
    medicationsText = fields.medicationsText;
    allergiesText = fields.allergiesText;
    conditionsText = fields.conditionsText;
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
    // Best-effort off-machine-backup nudge for EXISTING users (the
    // onboarding wizard only reaches new installs). Hidden on any status
    // error — never nag based on a failed fetch.
    if (!localStorage.getItem('ferriscribe-backup-nudge-dismissed')) {
      getBackupStatus()
        .then((s) => {
          if (backupNudgeAlive && !isProtected(s)) backupNudgeVisible = true;
        })
        .catch(() => {});
    }
  });

  onDestroy(() => {
    backupNudgeAlive = false;
    window.removeEventListener('keydown', handleGlobalKeydown);
  });

  // Import flow state
  let importedRecordingId = $state<string | null>(null);
  // Off-machine-backup nudge (existing users; dismissed is sticky via localStorage)
  let backupNudgeVisible = $state(false);
  // Guards the async status fetch against component teardown.
  let backupNudgeAlive = true;

  /** ✕ — permanent dismissal. The "Set up backup" action does NOT use
   *  this: navigating to the pane isn't completing setup, and a sticky
   *  dismissal there would kill the only existing-user reminder while
   *  backup is still unconfigured. */
  function dismissBackupNudge() {
    backupNudgeVisible = false;
    localStorage.setItem('ferriscribe-backup-nudge-dismissed', '1');
  }

  /** "Set up backup" — hide for this session only; the banner returns on
   *  the next launch until backup is genuinely configured. */
  function openBackupSettings() {
    backupNudgeVisible = false;
    settingsNav.navigateTo('backup');
  }

  let importedFilename = $state<string | null>(null);
  let importing = $state(false);
  let importError = $state<string | null>(null);

  // Track the recording ID the current pipeline status refers to
  let pipelineRecordingId = $state<string | null>(null);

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
    if (current?.stage === 'completed' && pipelineRecordingId) {
      getRecording(pipelineRecordingId).then((rec) => {
        soapNoteText = rec?.soap_note ?? null;
        pipelineMetadata = rec?.metadata ?? null;
        pipelineTokensPerSecond = rec ? latestTokensPerSecond(rec.metadata) : null;
      }).catch(() => {
        soapNoteText = null;
        pipelineMetadata = null;
        pipelineTokensPerSecond = null;
      });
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

  function clearAllContextFields() {
    // Both the freeform "Notes" box and the structured Patient Context
    // fields (medications / allergies / conditions) are tied to the
    // current encounter — fresh encounter, fresh form.
    contextText = '';
    medicationsText = '';
    allergiesText = '';
    conditionsText = '';
    ocr.clearOcr();
  }

  /** Combine notes + OCR text into the pipeline context string. */
  function buildPipelineContext(): string | undefined {
    const combined = [contextText.trim(), ocr.ocrTextDisplay.trim()]
      .filter(Boolean)
      .join('\n\n') || undefined;
    if (combined && combined.length > MAX_CONTEXT_CHARS) {
      toasts.error(
        `Supporting context is ${combined.length.toLocaleString()} characters (max ${MAX_CONTEXT_CHARS.toLocaleString()}). Please trim the OCR preview or notes.`,
      );
      return undefined;
    }
    return combined;
  }

  /** Wait for in-flight OCR to finish (up to 60s) so its text is included
   *  in the pipeline context. Prevents the race where recording stops while
   *  OCR chips are still in 'loading' status. Shows a toast so the user
   *  knows why the pipeline hasn't started yet. */
  async function waitForOcrSettled(): Promise<void> {
    if (!ocr.ocrLoading) return;
    toasts.add({
      message: 'Waiting for document OCR to complete before processing…',
      type: 'success',
      autoDismiss: true,
    });
    const deadline = Date.now() + 60_000;
    while (ocr.ocrLoading && Date.now() < deadline) {
      await new Promise((r) => setTimeout(r, 200));
    }
  }

  function handleStartRecording() {
    clearAllContextFields();
    importedRecordingId = null;
    importedFilename = null;
    importError = null;
    pipeline.clearCurrent();
    audio.startRecording();
  }

  function handleNewRecording() {
    clearAllContextFields();
    importedRecordingId = null;
    importedFilename = null;
    importError = null;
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

  async function maybeLaunchPipeline(recordingId: string) {
    // Wait for any in-flight OCR to finish so its text is included.
    await waitForOcrSettled();
    const info = await resolveSilenceInfo(recordingId);
    if (info?.is_silent) {
      openSilenceDialog(recordingId, info);
      return;
    }
    pipeline.launch(recordingId, buildPipelineContext(), undefined, buildPatientContext(medicationsText, allergiesText, conditionsText));
  }

  async function warnIfSilent(recordingId: string) {
    const info = await resolveSilenceInfo(recordingId);
    if (info?.is_silent) {
      openSilenceDialog(recordingId, info);
    }
  }

  function confirmSilentProcess() {
    const id = silenceDialogRecordingId;
    silenceDialogOpen = false;
    silenceDialogRecordingId = null;
    if (id) {
      pipelineRecordingId = id;
      pipeline.launch(id, buildPipelineContext(), undefined, buildPatientContext(medicationsText, allergiesText, conditionsText));
    }
  }

  function dismissSilenceDialog() {
    silenceDialogOpen = false;
    silenceDialogRecordingId = null;
  }

  function handleStopRecording() {
    audio.stop().then((recordingId) => {
      // The backend inserts the recording row during stop — a failed stop
      // means no row exists, and the stale lastRecordingId must not drive
      // the pipeline (it would target a nonexistent recording).
      if (!recordingId) return;

      pipelineRecordingId = recordingId;

      if (settings.state.auto_generate_soap) {
        maybeLaunchPipeline(recordingId);
      } else {
        warnIfSilent(recordingId);
      }
    });
  }

  /** Re-entry guard for Process Recording: maybeLaunchPipeline can park
   *  for up to 60 s (OCR settle) before pipeline.launch swaps the view —
   *  without this, extra clicks during that window double-invoke
   *  process_recording (duplicate transcription + SOAP). */
  let processLaunching = $state(false);

  function handleProcessRecording() {
    if (processLaunching) return;
    // A start/stop/cancel still resolving on the backend: the row may not
    // exist yet (stop inserts it) — processing now would fail with
    // "recording not found" while the UI claims it was saved.
    if (audio.busy) return;
    const recordingId = audio.state.lastRecordingId ?? importedRecordingId;
    if (!recordingId) return;
    pipelineRecordingId = recordingId;
    processLaunching = true;
    void maybeLaunchPipeline(recordingId).finally(() => {
      processLaunching = false;
    });
  }

  function handleRetry() {
    if (!pipelineRecordingId) return;
    pipeline.retry(pipelineRecordingId, buildPipelineContext(), undefined, buildPatientContext(medicationsText, allergiesText, conditionsText));
  }

  // W1 (R6): a preservation_failed "Retry Save Draft" persists the held
  // output WITHOUT re-running inference/full pipeline. It routes to the same
  // retry-preserve command the drafts banner uses, for the draft matching the
  // pipeline's recording.
  async function handleRetrySave() {
    const rid = pipelineRecordingId;
    if (!rid) {
      toasts.error('No unsaved pipeline recording is available. Nothing was saved.');
      return;
    }
    await generatedDrafts.retrySaveRecording(rid);
  }

  // Regenerate the SOAP note using the current Patient Context, without
  // re-running transcription. Reuses the stored transcript; overwrites the
  // existing SOAP note. Lets the clinician update patient context after the
  // initial pipeline run and fold it into a fresh note.
  let regenerating = $state(false);
  async function handleRegenerateSoap() {
    const rid = pipelineRecordingId;
    if (!rid || regenerating || generation.state.generating) return;
    regenerating = true;
    generation.startGenerating('soap', rid);
    try {
      const ctx = buildPipelineContext();
      const pc = buildPatientContext(medicationsText, allergiesText, conditionsText);
      const outcome = await generateSoap(rid, undefined, ctx, pc);
      await recordings.load();
      generation.finish();
      // W1 (R4): truthful outcome — success toast and chime ONLY for an
      // applied note. A retained draft / preservation failure must never
      // claim success or fire the completion chime.
      if (outcome.outcome === 'applied') {
        const rec = await getRecording(rid);
        soapNoteText = rec?.soap_note ?? null;
        pipelineMetadata = rec?.metadata ?? null;
        pipelineTokensPerSecond = rec ? latestTokensPerSecond(rec.metadata) : null;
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
      if (e instanceof OfflineCancelled) {
        generation.finish();
        return;
      }
      generation.setError(sanitizedErr(e) || 'Failed to regenerate SOAP note');
    } finally {
      regenerating = false;
    }
  }

  function handleCancelPipeline() {
    if (!pipelineRecordingId) return;
    pipeline.cancel(pipelineRecordingId);
  }

  async function handleUploadAudio() {
    importError = null;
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
      if (!selected) return;

      importing = true;
      const filePath = typeof selected === 'string' ? selected : selected;
      const recordingId = await importAudioFile(filePath);
      importedRecordingId = recordingId;
      importedFilename = filePath.split('/').pop()?.split('\\').pop() ?? 'audio file';
      await recordings.load();

      // Always launch — upload doesn't respect settings.state.auto_generate_soap (live recording still does).
      pipelineRecordingId = recordingId;
      // Same re-entry guard as handleProcessRecording: the OCR-settle
      // preamble can park for up to 60 s while the visible Process button
      // stays clickable — without the flag, a click there fires a second
      // process_recording invoke for the same recording.
      processLaunching = true;
      void maybeLaunchPipeline(recordingId).finally(() => {
        processLaunching = false;
      });
    } catch (e) {
      importError = sanitizedErr(e) || 'Import failed';
    } finally {
      importing = false;
    }
  }

  let copyStatus = $state<'idle' | 'copying' | 'copied'>('idle');

  async function handleCopySoap() {
    if (copyStatus !== 'idle') return;
    const rid = pipelineRecordingId;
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
    const rid = pipelineRecordingId;
    if (!rid) return;
    try {
      const rec = await getRecording(rid);
      if (rec?.soap_note) {
        rsvp.openSoap(rec.soap_note);
      } else {
        toasts.error('No SOAP note to read yet.');
      }
    } catch (e) {
      console.error('Failed to open speed reader:', e);
      toasts.error(`Failed to open speed reader: ${sanitizedErr(e)}`);
    }
  }

  // Global keyboard shortcuts for the Record tab.
  //   Space      — toggle record/stop
  //   Cmd+Enter  — generate (regenerate) SOAP for the selected recording
  // Both bail out when the user is typing in an input, textarea, or
  // contenteditable element so the shortcuts don't hijack normal text entry.
  function handleGlobalKeydown(e: KeyboardEvent) {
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
        target.isContentEditable)
    ) {
      // Focused interactive control: Space has native meaning (activate
      // the button / open the select) — don't hijack it as record-toggle.
      return;
    }

    // Space — toggle record/stop.
    // recording -> stop; idle/stopped/paused -> start a fresh recording.
    if (e.code === 'Space') {
      e.preventDefault();
      if (audio.state.state === 'recording') {
        handleStopRecording();
      } else {
        handleStartRecording();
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
  {#if backupNudgeVisible}
    <div class="backup-nudge" role="status">
      <span>
        Your recordings and notes currently exist only on this machine.
        Set up an encrypted backup to a drive or server to survive a disk failure.
      </span>
      <button
        class="nudge-action"
        onclick={openBackupSettings}
      >
        Set up backup
      </button>
      <button class="nudge-dismiss" onclick={dismissBackupNudge} title="Dismiss" aria-label="Dismiss backup reminder">
        ✕
      </button>
    </div>
  {/if}

  <RecordingHeader
    {onopenSettings}
    onStart={handleStartRecording}
    onStop={handleStopRecording}
    onNewRecording={handleNewRecording}
  />

  <div class="record-body">
    <div class="record-main">
      {#if pipeline.state.current && pipelineRecordingId}
        <PipelineStatus
          bind:copyStatus
          soapNoteText={soapNoteText}
          metadata={pipelineMetadata}
          tokensPerSecond={pipelineTokensPerSecond}
          {regenerating}
          onCancel={handleCancelPipeline}
          onRetry={handleRetry}
          onRetrySave={handleRetrySave}
          onCopySoap={handleCopySoap}
          onSpeedRead={handleSpeedRead}
          onRegenerate={handleRegenerateSoap}
        />
      {:else}
        <RecordingStateCards
          {importedRecordingId}
          {importedFilename}
          {importing}
          {importError}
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
  .backup-nudge {
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 10px 14px;
    margin-bottom: 10px;
    border: 1px solid var(--warning, #d97706);
    border-radius: var(--radius-md);
    background: var(--warning-bg);
    font-size: 13px;
    color: var(--text-primary);
  }
  .backup-nudge span { flex: 1; }
  .nudge-action {
    flex-shrink: 0;
    padding: 6px 14px;
    background: var(--accent-solid);
    color: var(--text-inverse);
    border: none;
    border-radius: var(--radius-sm);
    cursor: pointer;
    font-size: 12px;
    font-weight: 500;
  }
  .nudge-action:hover {
    background: var(--accent-solid-hover);
  }
  .nudge-dismiss {
    flex-shrink: 0;
    background: none;
    border: none;
    color: var(--text-secondary);
    cursor: pointer;
    font-size: 13px;
    padding: 2px 6px;
  }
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
