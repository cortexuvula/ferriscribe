<script lang="ts">
  import { onDestroy, untrack } from 'svelte';
  import { editLedger } from '../stores/editLedger.svelte';
  import { editorFrontier } from '../stores/editorFrontier';
  import { editParticipant } from '../stores/editParticipant';
  import type { ContentField } from '../api/editOperations';
  import type { Recording } from '../types';
  import { recordings, selectRecording } from '../stores/recordings.svelte';
  import { copyToClipboard } from '../utils/clipboard';
  import RichEditor from '../components/RichEditor.svelte';
  import TranscriptView from '../components/TranscriptView.svelte';
  import { rsvp } from '../stores/rsvp.svelte';
  import type { DocKind } from '../stores/rsvp.svelte';
  import { resolveIcdCodes, billingCodesLabel } from '../icd';
  import { icd9 as icd9Store } from '../stores/icd9.svelte';
  import { settings } from '../stores/settings.svelte';
  import IcdCodeList from '../components/IcdCodeList.svelte';
  import {
    buildCopyText,
    copyDecision,
    type CopyAction,
  } from '../utils/copyLogic';
  import { save as saveDialog } from '@tauri-apps/plugin-dialog';
  import { exportAudio } from '../api/export';
  import ExportDocumentMenu from '../components/ExportDocumentMenu.svelte';
  import { fetchAudioFromServer } from '../api/contentSync';
  import { toasts } from '../stores/toasts.svelte';
  import { settingsNav } from '../stores/settingsNav.svelte';
  import { sanitizedErr } from '../utils/sanitizedErr';
  import GeneratedDraftsBanner from '../components/GeneratedDraftsBanner.svelte';
  import { generatedDrafts } from '../stores/generatedDrafts.svelte';

  const { tabId }: { tabId: 'transcript' | 'soap' | 'referral' | 'letter' | 'peer_discussion' } = $props();

  type TabConfig = { field: keyof Recording; label: string };

  const tabConfigs: Record<string, TabConfig> = {
    transcript:       { field: 'transcript',       label: 'Transcript' },
    soap:             { field: 'soap_note',         label: 'SOAP Note' },
    referral:         { field: 'referral',          label: 'Referral Letter' },
    letter:           { field: 'letter',            label: 'Patient Letter' },
    peer_discussion:  { field: 'peer_discussion',   label: 'Peer Discussion' },
  };

  const config = $derived(tabConfigs[tabId]);
  const durableContent = $derived(
    recordings.selectedRecording
      ? (recordings.selectedRecording[config.field] as string | null) ?? ''
      : null
  );

  const target = $derived.by(() => {
    $editorFrontier;
    return recordings.selectedRecording
      ? editorFrontier.target(recordings.selectedRecording.id, config.field as ContentField) : null;
  });
  const readonly = $derived(
    !$editParticipant.ready ||
      !target ||
      $editLedger.isFrozen() ||
      $editLedger.publicationSealed(target),
  );
  const hasPendingDebounce = $derived.by(() => {
    void $editorFrontier;
    return target !== null && editorFrontier.hasPendingTimer(target);
  });
  const content = $derived.by(() => {
    $editLedger;
    return target && durableContent !== null ? editorFrontier.value(target, durableContent) : durableContent;
  });
  const draftValue = $derived(target && $editLedger.needsAttention(target) ? $editLedger.getLatest(target) : null);

  // Billing codes for the soap tab. New-format recordings carry them in
  // `metadata.icd_codes` (the note body is code-free); legacy recordings
  // fall back to mining the note text. Persisted entries validate against
  // their own stored `kind` (ICD-9 BC MSP, ICD-10-CM, or WHO ICD-11 MMS)
  // via `icd9Store.validationCache` (populated asynchronously in `$effect`).
  const icdCodes = $derived(
    tabId === 'soap' && content
      ? resolveIcdCodes(
          recordings.selectedRecording?.metadata ?? null,
          content,
          icd9Store.codeSet,
          settings.state.icd_version,
          icd9Store.descriptions,
          icd9Store.validationCache ?? null,
        )
      : []
  );

  $effect(() => {
    if (tabId !== 'soap') return;
    void icd9Store.ensureValidated?.(
      icdCodes.map((c) => ({ code: c.bare, kind: c.kind ?? 'icd9' })),
      recordings.selectedRecording?.id ?? 'editor',
    );
  });

  // Structured transcript segments from recording metadata (stored by backend
  // during transcription). Used by TranscriptView for rich speaker display.
  // Validated with a type guard so a malformed payload renders as empty
  // rather than crashing TranscriptView on an unexpected shape.
  function isTranscriptSegments(
    v: unknown,
  ): v is Array<{ speaker: string | null; text: string; start: number; end: number }> {
    return (
      Array.isArray(v) &&
      v.every(
        (seg) =>
          typeof seg === 'object' &&
          seg !== null &&
          typeof (seg as Record<string, unknown>).text === 'string' &&
          typeof (seg as Record<string, unknown>).start === 'number' &&
          typeof (seg as Record<string, unknown>).end === 'number' &&
          ((seg as Record<string, unknown>).speaker === null ||
            typeof (seg as Record<string, unknown>).speaker === 'string'),
      )
    );
  }
  const transcriptSegments = $derived.by(() => {
    // Suppress stale pre-edit segments whenever an unsaved draft or newer
    // ledger value supersedes durableContent, so view mode always matches
    // the text that Copy exports and Edit displays.
    if (draftValue !== null || content !== durableContent) return undefined;
    const raw = recordings.selectedRecording?.metadata?.transcript_segments;
    return isTranscriptSegments(raw) ? raw : undefined;
  });

  // Recording-level diarization outcome for TranscriptView.
  // TRANSPORT, not inference: read verbatim from recording metadata.
  // The six-value contract (ui-consultant, signed off by Codie):
  //   'off'                       = labelling not requested
  //   'skipped'                   = requested but did not run (e.g. models unavailable)
  //   'failed'                    = attempted and errored
  //   'completed'                 = ran, all segments labelled
  //   'completed-with-unassigned' = ran, some spans unattributed
  //   'unknown'                   = frontend-only fallback, metadata absent
  // Absent/unrecognised values fall back to 'unknown' — we must not assert
  // knowledge we don't have (never 'off', never re-derived from segments).
  const DIARIZATION_OUTCOMES = [
    'off',
    'skipped',
    'failed',
    'completed',
    'completed-with-unassigned',
    'unknown',
  ] as const;
  type DiarizationOutcomeValue = (typeof DIARIZATION_OUTCOMES)[number];
  const diarizationOutcome = $derived.by(() => {
    const raw = recordings.selectedRecording?.metadata?.diarization_outcome;
    if ((DIARIZATION_OUTCOMES as readonly string[]).includes(raw as string)) {
      return raw as DiarizationOutcomeValue;
    }
    return 'unknown' as const;
  });

  // Persisted reason code for the skipped/failed outcome, transported
  // verbatim from metadata. The backend writes bounded identifiers only
  // (REASON_MODELS_UNAVAILABLE = 'models_unavailable', see
  // src-tauri/src/commands/transcription/inner.rs). Anything else — missing,
  // unrecognised, or a value that doesn't apply to the current outcome —
  // yields undefined so TranscriptView shows generic wording and never
  // invents a cause.
  const DIARIZATION_SKIP_REASONS = ['models_unavailable'] as const;

  function isKnownSkipReason(value: unknown): value is (typeof DIARIZATION_SKIP_REASONS)[number] {
    return typeof value === 'string' && (DIARIZATION_SKIP_REASONS as readonly string[]).includes(value);
  }

  const diarizationSkipReason = $derived.by(() => {
    if (diarizationOutcome !== 'skipped') return undefined;
    const raw = recordings.selectedRecording?.metadata?.diarization_reason;
    return isKnownSkipReason(raw) ? raw : undefined;
  });

  // Persisted reason code for the FAILED outcome, transported verbatim —
  // same discipline as diarizationSkipReason. The backend writes bounded
  // codes ('provider_error' and 'word_alignment_incomplete' in transcription
  // inner.rs); anything else yields undefined so TranscriptView shows
  // generic wording and never invents a cause.
  const DIARIZATION_FAIL_REASONS = ['provider_error', 'word_alignment_incomplete'] as const;

  function isKnownFailReason(value: unknown): value is (typeof DIARIZATION_FAIL_REASONS)[number] {
    return typeof value === 'string' && (DIARIZATION_FAIL_REASONS as readonly string[]).includes(value);
  }

  const diarizationFailReason = $derived.by(() => {
    if (diarizationOutcome !== 'failed') return undefined;
    const raw = recordings.selectedRecording?.metadata?.diarization_reason;
    return isKnownFailReason(raw) ? raw : undefined;
  });

  // Affordance for the skipped outcome: opens the Settings dialog on the
  // Audio pane via the shared navigation store (App.svelte's effect opens
  // the dialog on any requestedSection). Explicit user action only — no
  // automatic retry, per the contract.
  function openAudioSettings() {
    settingsNav.navigateTo('audio');
  }

  let copyStatus = $state<'idle' | 'copying' | 'copied' | 'copy-blocked'>('idle');
  let saveError: string | null = $state(null);
  let blockReason: string | null = $state(null);
  let blockRemedy: string | null = $state(null);
  let copyBadgeTimer: ReturnType<typeof setTimeout> | null = null;
  let disposed = false;
  let identityError = $state('');
  let retryingSave = $state(false);
  let lastRecordingId: string | null = null;
  const saveStatus = $derived.by(() => {
    if (!target) return 'idle';
    const receipt = $editLedger.savedReceipt(target);
    const generation = editorFrontier.identity(target.recordingId)?.generations[target.field];
    if ($editLedger.isSaved(target) && content === $editLedger.getLatest(target) && receipt && generation && BigInt(generation) <= BigInt(receipt.resultGeneration)) return 'saved';
    const states = $editLedger.opStates(target);
    if (states.some((s) => s === 'registering' || s === 'registered' || s === 'saving')) return 'saving';
    if ($editLedger.needsAttention(target)) {
      const currentOpId = $editLedger.currentOperationId(target);
      const currentOpState = currentOpId ? $editLedger.opState(target, currentOpId) : null;
      const hasFailedOp =
        $editLedger.conflictCurrentGeneration(target) !== null ||
        currentOpState === 'failed' ||
        currentOpState === 'conflict' ||
        currentOpState === 'refused' ||
        currentOpState === 'registration-failed' ||
        currentOpState === 'applied' ||
        saveError !== null;
      return hasFailedOp ? 'error' : 'unsaved';
    }
    return 'idle';
  });
  const exportDisabled = $derived(
    saveStatus === 'saving' || saveStatus === 'unsaved' || saveStatus === 'error',
  );
  const exportDisabledReason = $derived(
    saveStatus === 'error'
      ? 'Save failed — retry saving your edits before exporting'
      : saveStatus === 'saving' || saveStatus === 'unsaved'
        ? 'Wait for edits to finish saving before exporting'
        : undefined,
  );
  const hasTranscriptDraft = $derived(
    target !== null &&
      $editLedger.getLatest(target) !== null &&
      (!$editLedger.isSaved(target) ||
        content !== durableContent ||
        $editLedger.getLatest(target) !== content),
  );
  // Clear any prior error message once the active target reaches 'saved' so
  // resolved errors never poison a subsequent edit's 1s debounce window.
  $effect(() => {
    if (saveStatus === 'saved' && saveError !== null) {
      saveError = null;
    }
  });
  $effect(() => {
    const id = recordings.selectedRecording?.id ?? null;
    const ready = $editParticipant.ready;
    let cancelled = false;
    // Reset recording-scoped UI state whenever the selected recording changes
    // (including clearing to null) so errors/copy-blocked banners from Patient A
    // never bleed into Patient B.
    if (id !== lastRecordingId) {
      lastRecordingId = id;
      saveError = null;
      identityError = '';
      copyStatus = 'idle';
      blockReason = null;
      blockRemedy = null;
      retryingSave = false;
      if (copyBadgeTimer) {
        clearTimeout(copyBadgeTimer);
        copyBadgeTimer = null;
      }
    }
    // Stage17 E2 (W1): reload the conflict-draft review list whenever the
    // selected recording changes (untracked: the load result itself is not
    // a dependency of this effect).
    if (id) untrack(() => { void generatedDrafts.load(); });
    if (id && ready) untrack(() => {
      void editorFrontier.prepare(id, () => !cancelled && !disposed && recordings.selectedRecording?.id === id)
        .then(() => { if (!cancelled) identityError = ''; })
        .catch(() => { if (!cancelled) identityError = 'Unable to sync this document for editing. Click Refresh document to try again; editing is paused until synced.'; });
    });
    return () => { cancelled = true; };
  });
  onDestroy(() => {
    disposed = true;
    if (copyBadgeTimer) clearTimeout(copyBadgeTimer);
    // No unmount flush/clear: accepted text, timers and operations belong
    // to document-lifetime services, not this selected view.
  });
  function onDraftChange(value: string): boolean {
    if (!target || !editorFrontier.admit(target, value)) return false;
    return true;
  }
  function onEditorChange(value: string): boolean {
    const t = target;
    if (!t || readonly) return false;
    // Done uses the already-admitted transcript draft. Every other input
    // admits synchronously before optimistic display or debounce.
    if (editLedger.getLatest(t) !== value && !editorFrontier.admit(t, value)) return false;
    const rec = recordings.selectedRecording;
    if (!rec || rec.id !== t.recordingId || editorFrontier.identity(rec.id)?.incarnation !== t.incarnation) return false;
    // Mirror backend recordings_edit.rs: editing the transcript invalidates
    // stored diarization segments so TranscriptView renders the edited text
    // immediately instead of reverting to stale `metadata.transcript_segments`.
    let nextMetadata = rec.metadata;
    if (t.field === 'transcript' && rec.metadata && rec.metadata.transcript_segments !== undefined) {
      const rest = { ...rec.metadata };
      delete rest.transcript_segments;
      nextMetadata = rest;
    }
    recordings.selectedRecording = { ...rec, [t.field]: value, metadata: nextMetadata };
    editorFrontier.schedule(t, value);
    return true;
  }
  async function retrySave() {
    const t = target;
    if (!t || readonly || retryingSave) return;
    retryingSave = true;
    saveError = null;
    try {
      await editorFrontier.retry(t);
    } catch {
      if (!disposed && target === t) {
        saveError = 'Your recent changes have not been saved yet. Click Refresh document, review your text, then click Retry save.';
      }
    } finally {
      if (!disposed && target === t) {
        retryingSave = false;
      } else if (!disposed) {
        retryingSave = false;
      }
    }
  }
  async function refreshIdentity() {
    const t = target;
    const id = recordings.selectedRecording?.id;
    if (!id || !$editParticipant.ready || editLedger.isFrozen()) return;
    try {
      if (t) {
        const refreshed = await editorFrontier.refresh(t, () => !disposed && recordings.selectedRecording?.id === id && target?.incarnation === t.incarnation);
        if (!refreshed) return;
      } else await editorFrontier.prepare(id, () => !disposed && recordings.selectedRecording?.id === id);
      if (!disposed && recordings.selectedRecording?.id === id) { identityError = ''; saveError = 'Document synced. Your text is unchanged — review it, then click Retry save.'; }
    } catch { if (!disposed && recordings.selectedRecording?.id === id) identityError = 'Could not sync this document. Your text is unchanged — try Refresh document again before saving.'; }
  }

  async function handleCopy() {
    if (copyStatus !== 'idle') return;
    if (!content) return;

    // Transcript tab: epistemic gate + caveat prepend. The decision comes
    // from the pure copyLogic module — the same function the tests exercise.
    if (tabId === 'transcript') {
      // METADATA-ONLY gate: user-controlled text is never evidence of
      // safety, so the decision reads only system-written persisted fields
      // (transcript_format_version + diarization_fold_evidence). The draft
      // is routed into the CLIPBOARD (Copy exports what is on screen) but
      // cannot influence the block decision — a typed marker must not
      // clear a block.
      const decision: CopyAction = copyDecision(
        recordings.selectedRecording?.metadata ?? null,
      );
      if (decision.action === 'block') {
        // HARD block (André's decision on the record): clipboard untouched,
        // no override. The reason + remedy render inline next to the button
        // so a clinician who does not hover still sees the path forward;
        // the button tooltip repeats them as an extra surface only.
        blockReason = decision.reason;
        blockRemedy = decision.remedy;
        copyStatus = 'copy-blocked';
        copyBadgeTimer = setTimeout(() => {
          copyBadgeTimer = null;
          copyStatus = 'idle';
          blockReason = null;
          blockRemedy = null;
        }, 6000);
        return;
      }
      copyStatus = 'copying';
      try {
        await copyToClipboard(buildCopyText(content, draftValue));
        copyStatus = 'copied';
        copyBadgeTimer = setTimeout(() => { copyBadgeTimer = null; copyStatus = 'idle'; }, 2000);
      } catch (e) {
        console.error('Failed to copy:', sanitizedErr(e));
        copyStatus = 'idle';
      }
      return;
    }

    // All other tabs: verbatim, no caveat, same draft routing.
    copyStatus = 'copying';
    const textToCopy = draftValue ?? content;
    try {
      await copyToClipboard(textToCopy);
      copyStatus = 'copied';
      copyBadgeTimer = setTimeout(() => { copyBadgeTimer = null; copyStatus = 'idle'; }, 2000);
    } catch (e) {
      console.error('Failed to copy:', sanitizedErr(e));
      copyStatus = 'idle';
    }
  }

  let exportingAudio = $state(false);

  async function handleExportAudio() {
    const rec = recordings.selectedRecording;
    if (!rec || exportingAudio) return;
    exportingAudio = true;
    try {
      const selected = await saveDialog({
        title: 'Export recording audio',
        defaultPath: `${rec.patient_name ?? rec.filename}.wav`,
        filters: [{ name: 'WAV', extensions: ['wav'] }],
      });
      if (!selected) return;
      await exportAudio(rec.id, selected);
      toasts.success('Audio exported as WAV');
    } catch (e) {
      toasts.error(sanitizedErr(e));
    } finally {
      exportingAudio = false;
    }
  }

  // On-demand audio fetch from the server (content sync archives audio on the
  // server and pulls it back only when the user wants to play/export it).
  let fetchingAudio = $state(false);

  async function handleFetchAudio() {
    const rec = recordings.selectedRecording;
    if (!rec || fetchingAudio) return;
    fetchingAudio = true;
    try {
      await fetchAudioFromServer(rec.id);
      // Recheck selection at delivery of the audio producer, then the
      // shared read path checks identity/frontier again at content delivery.
      if (disposed || recordings.selectedRecording?.id !== rec.id) return;
      await selectRecording(rec.id);
      toasts.success('Audio fetched from server');
    } catch (e) {
      toasts.error(sanitizedErr(e));
    } finally {
      fetchingAudio = false;
    }
  }

  function handleSpeedRead() {
    if (!content) return;
    const map: Record<string, DocKind> = {
      soap_note: 'soap',
      referral: 'referral',
      letter: 'letter',
      chat: 'letter', // chat/synopsis-like documents read generically
    };
    const kind: DocKind = map[config.field] ?? 'letter';
    if (kind === 'soap') {
      rsvp.openSoap(content);
    } else {
      rsvp.openGeneric(content, kind);
    }
  }
</script>

<div class="editor-tab">
  <div class="editor-header">
    <div class="editor-header-left">
      <h2 class="doc-type">{config.label}</h2>
      {#if recordings.selectedRecording?.patient_name}
        <span class="patient-name">— {recordings.selectedRecording.patient_name}</span>
      {/if}
    </div>
    <div class="editor-header-right">
      {#if saveStatus === 'saving'}
        <span class="save-status saving">Saving…</span>
      {:else if saveStatus === 'saved'}
        <span class="save-status saved">Saved</span>
      {:else if saveStatus === 'unsaved'}
        <span class="save-status unsaved">Unsaved changes</span>
        {#if !hasPendingDebounce}
          <button class="btn-copy" disabled={readonly || retryingSave} onclick={() => void retrySave()}>Retry save</button>
        {/if}
      {:else if saveStatus === 'error'}
        <span class="save-status error" title={saveError ?? undefined}>Save failed</span>
        <button class="btn-copy" disabled={readonly || retryingSave} onclick={() => void retrySave()}>Retry save</button>
      {/if}
      {#if content}
        {#if tabId !== 'transcript'}
          <button class="btn-copy" onclick={handleSpeedRead} title="Speed Read (Cmd/Ctrl+Shift+R)">
            Speed Read
          </button>
          {#if recordings.selectedRecording}
            <ExportDocumentMenu
              recordingId={recordings.selectedRecording.id}
              exportType={tabId}
              patientName={recordings.selectedRecording.patient_name}
              createdAt={recordings.selectedRecording.created_at}
              includeFhir={tabId === 'soap'}
              disabled={exportDisabled}
              disabledTitle={exportDisabledReason}
            />
          {/if}
        {/if}
        <button
          class="btn-copy"
          class:copied={copyStatus === 'copied'}
          class:copy-blocked={copyStatus === 'copy-blocked'}
          onclick={handleCopy}
          disabled={copyStatus !== 'idle'}
          title={copyStatus === 'copy-blocked' && blockReason && blockRemedy ? `${blockReason} ${blockRemedy}` : undefined}
          aria-describedby={copyStatus === 'copy-blocked' ? 'copy-block-msg' : undefined}
        >
          {#if copyStatus === 'copying'}
            Copying…
          {:else if copyStatus === 'copied'}
            Copied!
          {:else if copyStatus === 'copy-blocked'}
            Copy blocked
          {:else}
            Copy
          {/if}
        </button>
        {#if tabId === 'transcript' && recordings.selectedRecording}
          <button
            class="btn-copy"
            onclick={handleExportAudio}
            disabled={exportingAudio}
            title="Export the recording audio as a standard WAV file (decrypted, 16-bit PCM)"
          >
            {#if exportingAudio}Exporting…{:else}Export Audio{/if}
          </button>
          {#if settings.state.sync_content}
            <button
              class="btn-copy"
              onclick={handleFetchAudio}
              disabled={fetchingAudio}
              title="Fetch this recording's audio from the server over your Tailscale connection"
            >
              {#if fetchingAudio}Fetching…{:else}Fetch Audio from Server{/if}
            </button>
          {/if}
        {/if}
        {#if (icd9Store.loadError || icd9Store.validationError) && tabId === 'soap'}
          <button
            class="icd-validation-notice"
            title="The offline ICD code catalog could not be validated. Codes are shown neutrally without billing warnings."
            onclick={() => void (icd9Store.retryValidation ? icd9Store.retryValidation() : icd9Store.retry())}
          >
            ICD validation unavailable — click to retry
          </button>
        {/if}
      {/if}
    </div>
    {#if content && copyStatus === 'copy-blocked' && blockReason && blockRemedy}
      <div id="copy-block-msg" class="copy-block-message" data-testid="copy-block-message" role="status">
        <span class="copy-block-reason">{blockReason}</span>
        <span class="copy-block-remedy">{blockRemedy}</span>
      </div>
    {/if}
  </div>

  {#if $editParticipant.message || identityError || saveStatus === 'error'}
    <div class="editor-status-banner">
      {#if $editParticipant.message}<p class="editor-notice" role="status">{$editParticipant.message}</p>{/if}
      {#if identityError}<p class="editor-notice error" role="alert">{identityError}</p>{/if}
      {#if saveStatus === 'error'}
        <p class="editor-notice error" role="status">
          Unsaved edits retained. {saveError ?? 'Your changes could not be saved yet. Click Retry save or Refresh document before closing.'}
        </p>
      {/if}
      {#if recordings.selectedRecording && (identityError || saveStatus === 'error')}
        <button
          class="btn-copy"
          disabled={!$editParticipant.ready || $editLedger.isFrozen()}
          onclick={() => void refreshIdentity()}
        >
          Refresh document
        </button>
      {/if}
    </div>
  {/if}
  <GeneratedDraftsBanner />

  {#if icdCodes.length > 0}
    <div class="icd-strip">
      <IcdCodeList codes={icdCodes} label={billingCodesLabel(settings.state.icd_version, icdCodes)} />
    </div>
  {/if}

  {#if content === null}
    <div class="empty-state">
      <div class="empty-icon">📄</div>
      <h3>No recording selected</h3>
      <p>Select a recording from the <strong>Recordings</strong> tab to view its {config.label.toLowerCase()}.</p>
    </div>
  {:else if content === '' && (!target || $editLedger.getLatest(target) === null)}
    <div class="empty-state">
      <div class="empty-icon">✏</div>
      <h3>No {config.label} yet</h3>
      <p>Go to the <strong>Generate</strong> tab to create this document.</p>
    </div>
  {:else}
    {#key `${recordings.selectedRecording?.id}|${target?.incarnation ?? 'identity-pending'}|${config.field}`}
    {#if tabId === 'transcript'}
      <TranscriptView {readonly} value={content} segments={transcriptSegments} diarizationOutcome={diarizationOutcome} skipReason={diarizationSkipReason} failReason={diarizationFailReason} hasDraft={hasTranscriptDraft} onOpenAudioSettings={openAudioSettings} placeholder="No content…" onChange={onEditorChange} onDraftChange={onDraftChange} />
    {:else}
      <RichEditor {readonly} value={content} placeholder="No content…" onChange={onEditorChange} />
    {/if}
    {/key}
  {/if}
</div>

<style>
  .editor-tab {
    flex: 1;
    min-height: 0;
    min-width: 0;
    display: flex;
    flex-direction: column;
    overflow-y: auto;
    overflow-x: hidden;
  }

  .editor-tab > :global(.rich-editor-wrapper),
  .editor-tab > :global(.transcript-view) {
    flex: 1 0 11rem;
    max-height: 100%;
    min-width: 0;
  }

  .editor-header {
    display: flex;
    flex-wrap: wrap;
    gap: 8px 16px;
    align-items: center;
    justify-content: space-between;
    padding: 12px 16px;
    border-bottom: 1px solid var(--border);
    background-color: var(--bg-secondary);
    flex-shrink: 0;
  }

  .editor-header-left {
    display: flex;
    flex-wrap: wrap;
    min-width: 0;
    overflow-wrap: anywhere;
    align-items: baseline;
    gap: 8px;
  }

  .editor-header-right {
    display: flex;
    flex-wrap: wrap;
    min-width: 0;
    align-items: center;
    gap: 8px;
  }

  .doc-type {
    font-size: 15px;
    font-weight: 600;
    color: var(--text-primary);
  }

  .patient-name {
    font-size: 13px;
    color: var(--text-secondary);
  }

  .save-status {
    font-size: 12px;
    font-weight: 500;
    padding: 3px 8px;
    border-radius: var(--radius-sm);
  }

  .save-status.saving {
    color: var(--text-secondary);
  }

  .save-status.unsaved {
    color: var(--text-secondary);
  }

  .save-status.saved {
    color: var(--success-text);
    background-color: var(--success-bg);
  }

  .save-status.error {
    color: var(--danger-text);
    cursor: help;
  }

  .btn-copy {
    flex-shrink: 0;
    padding: 5px 12px;
    font-size: 12px;
    font-weight: 500;
    color: var(--text-primary);
    background-color: var(--bg-tertiary, #374151);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    cursor: pointer;
    transition: background-color 0.15s ease, color 0.15s ease, border-color 0.15s ease;
  }

  .btn-copy:hover:not(:disabled) {
    background-color: var(--bg-hover);
    color: var(--text-primary);
  }

  .btn-copy:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }

  .editor-status-banner {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 8px 12px;
    padding: 8px 16px;
    background-color: var(--bg-secondary);
    border-bottom: 1px solid var(--border);
    flex-shrink: 0;
  }

  .editor-notice {
    margin: 0;
    font-size: 12px;
    line-height: 1.4;
    color: var(--text-secondary);
  }

  .editor-notice.error {
    color: var(--danger-text);
  }

  /* Keep the complete explanation below the wrapping controls. Squeezing it
     between buttons can clip Export Audio and consume the editing viewport. */
  .btn-copy.copy-blocked {
    border-color: var(--danger);
    color: var(--danger-text);
  }

  .copy-block-message {
    display: flex;
    flex-direction: column;
    gap: 4px;
    flex-basis: 100%;
    min-width: 0;
    overflow-wrap: anywhere;
    padding: 8px 10px;
    border-left: 3px solid var(--danger, #c0392b);
    font-size: 12px;
    line-height: 1.4;
    color: var(--text-primary);
  }

  .copy-block-reason {
    font-weight: 600;
  }

  .copy-block-remedy {
    color: var(--text-secondary, inherit);
  }

  .btn-copy.copied {
    color: var(--success-text);
    border-color: var(--success);
    background-color: var(--success-bg);
  }

  .empty-state {
    flex: 1;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    text-align: center;
    padding: 40px;
    gap: 8px;
    color: var(--text-secondary);
  }

  .empty-icon {
    font-size: 40px;
    margin-bottom: 8px;
  }

  h3 {
    font-size: 16px;
    font-weight: 500;
    color: var(--text-secondary);
  }

  p {
    font-size: 13px;
    line-height: 1.6;
  }

  strong {
    color: var(--text-secondary);
  }

  .icd-strip {
    flex-shrink: 0;
    padding: 8px 16px;
    background-color: var(--bg-secondary);
    border-bottom: 1px solid var(--border);
  }

  .icd-validation-notice {
    font-size: 11px;
    color: var(--warning-text);
    background: var(--warning-bg);
    border: 1px solid color-mix(in srgb, var(--warning) 35%, transparent);
    border-radius: var(--radius-sm, 4px);
    padding: 2px 8px;
    cursor: pointer;
    margin-left: 4px;
  }
  .icd-validation-notice:hover {
    background: color-mix(in srgb, var(--warning) 22%, transparent);
  }
</style>
