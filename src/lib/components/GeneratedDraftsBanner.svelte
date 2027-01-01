<script lang="ts">
  /**
   * Stage17 E2 conflict-draft banner/drawer (W1).
   *
   * Surfaces the unapplied encrypted conflict drafts — and any session
   * `preservation_failed` entries with a Retry Save Draft control — for
   * the currently selected ACTIVE recording. Truthful outcomes only:
   *   - Apply Draft is revision-qualified (an intervening edit returns a
   *     typed conflict — never an overwrite);
   *   - Dismiss is idempotent and never touches recording text;
   *   - Retry Save Draft persists an in-memory preservation failure;
   *   - the device-local encrypted-backup notice is always rendered.
   *
   * Accessibility: role=region with an aria-label, labelled buttons,
   * native tab order, Escape closes the preview drawer, and all colors
   * come from the app's light/dark token set.
   */
  import { tick } from 'svelte';
  import { generatedDrafts, type DraftSummary, type DraftDetail } from '../stores/generatedDrafts.svelte';
  import { recordings } from '../stores/recordings.svelte';
  import { editorFrontier } from '../stores/editorFrontier';
  import type { DraftInspection } from '../stores/generatedDrafts.svelte';
  let bannerEl = $state<HTMLElement | null>(null);
  let previewDrawerEl = $state<HTMLDivElement | null>(null);
  let inspection = $state<DraftInspection | null>(null);
  // Subscribe to identity/token changes as well as recording selection. A
  // drawer is a snapshot, never a live mixture of two recordings or epochs.
  const frontier = $derived($editorFrontier);
  $effect(() => {
    void frontier;
    void selectedId;
    const currentMatching = matching;
    if (inspection && !generatedDrafts.inspectionCurrent(inspection)) {
      closePreview();
      return;
    }
    if (
      previewOpen &&
      previewDraft &&
      !currentMatching.some(
        (d) => d.draftId === previewDraft?.draftId && d.jobId === previewDraft?.jobId,
      )
    ) {
      closePreview();
    }
  });

  let previewDraft = $state<DraftDetail | null>(null);
  let previewCurrentText = $state('');
  let previewError = $state<string | null>(null);
  let previewOpen = $state(false);
  let busyDraftCounts = $state<Record<string, number>>({});
  let previewTriggerEl: HTMLButtonElement | null = null;
  let previewTriggerJobId: string | null = null;
  /** Monotonic preview-request epoch: only the LATEST click may open the drawer. */
  let previewRequestEpoch = 0;

  function isDraftBusy(jobId: string): boolean {
    return (busyDraftCounts[jobId] ?? 0) > 0;
  }

  function markDraftBusy(jobId: string): void {
    busyDraftCounts = { ...busyDraftCounts, [jobId]: (busyDraftCounts[jobId] ?? 0) + 1 };
  }

  function unmarkDraftBusy(jobId: string): void {
    const next = (busyDraftCounts[jobId] ?? 1) - 1;
    if (next <= 0) {
      const copy = { ...busyDraftCounts };
      delete copy[jobId];
      busyDraftCounts = copy;
    } else {
      busyDraftCounts = { ...busyDraftCounts, [jobId]: next };
    }
  }

  const DEVICE_LOCAL_NOTICE =
    'Conflict drafts are stored encrypted on this device (and included in encrypted backups), never synced automatically to other devices.';

  const drafts = $derived(generatedDrafts.reviewable ?? []);
  // W1: isolation — only drafts for the CURRENTLY selected recording render.
  // A foreign recording's draft (e.g. still loaded from a prior selection)
  // must never surface under the new selection.
  const selectedId = $derived(recordings.selectedRecording?.id ?? null);
  const matching = $derived(selectedId ? drafts.filter((d) => d.recordingId === selectedId) : []);
  const visible = $derived(selectedId !== null && matching.length > 0);

  const CONFLICT_COPY: Record<string, string> = {
    target_modified_since_start:
      'The text was edited while this was generated — your edits were kept.',
    input_modified_since_start:
      'A document this was generated from changed while it was being generated.',
    frontier_dirty_or_uncertain:
      'Unsaved editor work existed when this completed — your text was kept.',
  };

  function conflictCopy(d: DraftSummary): string {
    return CONFLICT_COPY[d.conflictReason] ?? 'Your text was kept; this output awaits review.';
  }

  function fieldLabel(field: string): string {
    switch (field) {
      case 'transcript': return 'Transcript';
      case 'soap_note': return 'SOAP note';
      case 'referral': return 'Referral letter';
      case 'letter': return 'Patient letter';
      case 'peer_discussion': return 'Peer discussion';
      case 'synopsis': return 'Synopsis';
      default: return field;
    }
  }

  function findPreviewButton(jobId: string | null): HTMLButtonElement | null {
    if (!jobId || !bannerEl) return null;
    for (const btn of bannerEl.querySelectorAll<HTMLButtonElement>('button[data-preview-job]')) {
      if (btn.getAttribute('data-preview-job') === jobId) return btn;
    }
    return null;
  }

  async function openPreview(d: DraftSummary, triggerEl?: HTMLButtonElement | null) {
    const resolvedTrigger = triggerEl ?? findPreviewButton(d.jobId);
    closePreview();
    previewTriggerEl = resolvedTrigger;
    previewTriggerJobId = d.jobId;
    markDraftBusy(d.jobId);
    const epoch = ++previewRequestEpoch;
    previewError = null;
    try {
      // W1: never present a truncated `bodyPreview` as full generated content.
      // retry_memory entries have no persisted detail and render only the
      // Retry action; a `db` entry whose detail fetch fails must NOT open a
      // preview that shows a truncated preview as if it were the whole body.
      if (d.source === 'retry_memory') {
        previewDraft = null;
        previewOpen = false;
        return;
      }
      const captured = generatedDrafts.inspect(d);
      if (!captured) return;
      inspection = captured;
      const detail = await generatedDrafts.detail(d.draftId);
      if (epoch !== previewRequestEpoch) return; // a newer preview request won
      if (!detail) {
        // Detail failure is VISIBLE, never a silent close or truncated body.
        previewDraft = null;
        previewOpen = false;
        previewError = 'The full draft preview could not be loaded.';
        return;
      }
      if (!generatedDrafts.inspectionCurrent(captured) || detail.recordingId !== captured.recordingId ||
          detail.incarnation !== captured.incarnation || detail.field !== captured.field) {
        closePreview();
        previewError = 'The recording changed. Preview the current draft again.';
        return;
      }
      previewDraft = detail;
      previewCurrentText = captured.text;
      previewOpen = true;
      void tick().then(() => {
        if (
          previewOpen &&
          bannerEl &&
          previewDrawerEl &&
          bannerEl.clientHeight > 0 &&
          bannerEl.scrollHeight > bannerEl.clientHeight
        ) {
          bannerEl.scrollTop = Math.max(0, previewDrawerEl.offsetTop - bannerEl.offsetTop - 8);
        }
      });
    } finally {
      unmarkDraftBusy(d.jobId);
    }
  }

  function closePreview(opts?: { restoreFocus?: boolean }) {
    const shouldRestore = Boolean(opts?.restoreFocus && previewOpen);
    const savedEl = previewTriggerEl;
    const savedJobId = previewTriggerJobId;
    previewRequestEpoch++;
    if (inspection) generatedDrafts.invalidateInspection(inspection.draftId);
    inspection = null;
    previewDraft = null;
    previewCurrentText = '';
    previewOpen = false;
    previewTriggerEl = null;
    previewTriggerJobId = null;
    if (shouldRestore) {
      const resolveTrigger = (): HTMLButtonElement | null =>
        (savedEl?.isConnected ? savedEl : null) ?? findPreviewButton(savedJobId);
      const immediate = resolveTrigger();
      if (immediate && !immediate.disabled) immediate.focus();
      void tick().then(() => {
        if (previewOpen) return;
        const post = resolveTrigger();
        if (post && !post.disabled && document.activeElement !== post) {
          post.focus();
        }
      });
    }
  }

  function onKeydown(e: KeyboardEvent) {
    if (e.key === 'Escape' && previewOpen) {
      e.stopPropagation();
      const a = document.activeElement;
      closePreview({ restoreFocus: !a || a === document.body || Boolean(previewDrawerEl?.contains(a)) });
    }
  }

  async function onApply(d: DraftSummary) {
    markDraftBusy(d.jobId);
    try {
      const result = await generatedDrafts.apply(d);
      if (result) closePreview();
    } finally {
      unmarkDraftBusy(d.jobId);
    }
  }

  async function onDismiss(d: DraftSummary) {
    markDraftBusy(d.jobId);
    try {
      await generatedDrafts.dismiss(d);
      if (
        previewDraft?.draftId === d.draftId ||
        previewDraft?.jobId === d.jobId ||
        inspection?.draftId === d.draftId
      ) {
        closePreview();
      }
    } finally {
      unmarkDraftBusy(d.jobId);
    }
  }

  async function onRetrySave(d: DraftSummary) {
    markDraftBusy(d.jobId);
    try {
      await generatedDrafts.retrySave(d);
    } finally {
      unmarkDraftBusy(d.jobId);
    }
  }

  async function onDiscardRetry(d: DraftSummary) {
    markDraftBusy(d.jobId);
    try {
      await generatedDrafts.discardRetry(d);
      if (
        previewDraft?.jobId === d.jobId ||
        (d.draftId && (previewDraft?.draftId === d.draftId || inspection?.draftId === d.draftId))
      ) {
        closePreview();
      }
    } finally {
      unmarkDraftBusy(d.jobId);
    }
  }
</script>

<svelte:window onkeydown={onKeydown} />

{#if visible}
  <section
    bind:this={bannerEl}
    class="drafts-banner"
    aria-label="Generated drafts kept for review"
    data-testid="generated-drafts-banner"
  >
    <div class="banner-head">
      <h3>
        {matching.length}
        {matching.length === 1 ? 'generated draft' : 'generated drafts'} kept for review
      </h3>
      <p class="notice" data-testid="device-local-notice">{DEVICE_LOCAL_NOTICE}</p>
    </div>

    <ul class="draft-list" aria-label="Kept drafts">
      {#each matching as d (d.jobId)}
        <li class="draft-row" data-field={d.field} data-lifecycle={d.lifecycleState}>
          <div class="draft-meta">
            <span class="field">{fieldLabel(d.field)}</span>
            <span class="reason">{conflictCopy(d)}</span>
            {#if d.providerName}
              <span class="provider">via {d.providerName}{d.modelName ? ` · ${d.modelName}` : ''}</span>
            {/if}
            {#if d.lifecycleState === 'preservation_failed'}
              <span class="lifecycle-failed" role="status">
                Not saved yet — held in this session’s memory
              </span>
            {/if}
          </div>
          <div class="draft-actions" role="group" aria-label={`Actions for ${fieldLabel(d.field)} draft`}>
            {#if d.lifecycleState !== 'preservation_failed'}
              <button
                type="button"
                class="btn secondary"
                data-preview-job={d.jobId}
                onclick={(e) => openPreview(d, e.currentTarget)}
                disabled={isDraftBusy(d.jobId)}
                aria-label={`Preview kept ${fieldLabel(d.field)} draft`}
              >
                Preview
              </button>
              <button
                type="button"
                class="btn primary"
                onclick={() => onApply(d)}
                disabled={isDraftBusy(d.jobId) || !previewOpen || inspection?.draftId !== d.draftId}
                aria-label={`Apply kept ${fieldLabel(d.field)} draft`}
              >
                Apply Draft
              </button>
              <button
                type="button"
                class="btn secondary"
                onclick={() => onDismiss(d)}
                disabled={isDraftBusy(d.jobId)}
                aria-label={`Dismiss kept ${fieldLabel(d.field)} draft`}
              >
                Dismiss Draft
              </button>
            {:else}
              <button
                type="button"
                class="btn primary"
                onclick={() => onRetrySave(d)}
                disabled={isDraftBusy(d.jobId)}
                aria-label={`Retry saving the unsaved ${fieldLabel(d.field)} draft`}
              >
                Retry Save Draft
              </button>
              <button
                type="button"
                class="btn secondary"
                onclick={() => onDiscardRetry(d)}
                disabled={isDraftBusy(d.jobId)}
                aria-label={`Discard unsaved ${fieldLabel(d.field)} draft`}
              >
                Discard Draft
              </button>
            {/if}
          </div>
        </li>
      {/each}
    </ul>

    {#if previewError}
      <p class="preview-error" role="status" data-testid="draft-preview-error">{previewError}</p>
    {/if}

    {#if previewOpen && previewDraft}
      <div
        bind:this={previewDrawerEl}
        class="preview-drawer"
        role="dialog"
        aria-modal="false"
        aria-label={`Preview of kept ${fieldLabel(previewDraft.field)} draft`}
        data-testid="draft-preview"
      >
        <div class="preview-head">
          <h4>Current text vs generated draft — {fieldLabel(previewDraft.field)}</h4>
          <button
            type="button"
            class="btn secondary"
            onclick={() => closePreview({ restoreFocus: true })}
            aria-label="Close draft preview"
          >
            Close (Esc)
          </button>
        </div>
        <div class="preview-columns">
          <div class="preview-col">
            <h5>Current clinician text</h5>
            <pre aria-label="Current clinician text">{previewCurrentText}</pre>
          </div>
          <div class="preview-col draft">
            <h5>Generated draft (kept)</h5>
            <pre aria-label="Generated draft text">{previewDraft.body}</pre>
          </div>
        </div>
        <p class="preview-note">
          Captured generation {previewDraft.capturedTargetGeneration} → observed {previewDraft.observedTargetGeneration}.
          Applying overwrites the current text only after the backend re-checks it.
        </p>
      </div>
    {/if}
  </section>
{/if}

<style>
  .drafts-banner {
    background: var(--bg-card, #fff);
    border: 1px solid var(--warning, #f08c00);
    border-radius: var(--radius-md, 8px);
    box-shadow: var(--shadow-sm);
    padding: 0.75rem 1rem;
    margin: 0.5rem 0 1rem;
    color: var(--text-primary, #212529);
    flex-shrink: 0;
    max-height: min(65vh, 42rem);
    overflow-y: auto;
    overflow-x: hidden;
  }
  .banner-head h3 {
    margin: 0 0 0.25rem;
    font-size: 1rem;
  }
  .notice {
    margin: 0 0 0.5rem;
    font-size: 0.8rem;
    color: var(--text-secondary, #495057);
  }
  .draft-list {
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 0.5rem;
  }
  .draft-row {
    display: flex;
    flex-wrap: wrap;
    gap: 0.5rem 1rem;
    align-items: center;
    justify-content: space-between;
    border-top: 1px solid var(--border-light, #e9ecef);
    padding: 0.5rem 0;
  }
  .draft-meta {
    display: flex;
    flex-direction: column;
    gap: 0.15rem;
    min-width: min(14rem, 100%);
    flex: 1 1 16rem;
  }
  .field { font-weight: 600; }
  .reason { font-size: 0.85rem; color: var(--text-secondary, #495057); }
  .provider { font-size: 0.75rem; color: var(--text-secondary, #495057); }
  .lifecycle-failed { font-size: 0.8rem; color: var(--danger, #e03131); font-weight: 600; }
  .preview-error { font-size: 0.8rem; color: var(--danger, #e03131); margin-top: 0.5rem; }
  .draft-actions { display: flex; gap: 0.5rem; flex-wrap: wrap; }
  .btn {
    border: 1px solid var(--border, #dee2e6);
    border-radius: var(--radius-sm, 4px);
    padding: 0.35rem 0.75rem;
    font-size: 0.85rem;
    cursor: pointer;
    background: var(--bg-secondary, #f8f9fa);
    color: var(--text-primary, #212529);
  }
  .btn:hover:not(:disabled) { background: var(--bg-hover, #f1f3f5); }
  .btn:disabled { opacity: 0.6; cursor: default; }
  .btn.primary {
    background: var(--accent-solid, #3b5bdb);
    border-color: var(--accent-solid, #3b5bdb);
    color: var(--text-inverse, #fff);
  }
  .btn.primary:hover:not(:disabled) {
    background: var(--accent-solid-hover, #364fc7);
    border-color: var(--accent-solid-hover, #364fc7);
  }
  .preview-drawer {
    margin-top: 0.75rem;
    border-top: 1px solid var(--border, #dee2e6);
    padding-top: 0.75rem;
  }
  .preview-head { display: flex; flex-wrap: wrap; justify-content: space-between; align-items: center; gap: 0.5rem 1rem; }
  .preview-head h4 { margin: 0; font-size: 0.95rem; }
  .preview-columns {
    display: grid;
    grid-template-columns: 1fr 1fr;
    gap: 0.75rem;
    margin-top: 0.5rem;
  }
  @media (max-width: 700px) {
    .preview-columns { grid-template-columns: 1fr; }
  }
  .preview-col { min-width: 0; }
  .preview-col h5 { margin: 0 0 0.25rem; font-size: 0.8rem; color: var(--text-secondary, #495057); }
  .preview-col pre {
    margin: 0;
    max-height: min(16rem, 36vh);
    overflow: auto;
    background: var(--bg-code, #f1f3f5);
    border: 1px solid var(--border-light, #e9ecef);
    border-radius: var(--radius-sm, 4px);
    padding: 0.5rem;
    font-size: 0.8rem;
    white-space: pre-wrap;
    word-break: break-word;
  }
  .preview-col.draft pre { border-color: var(--warning, #f08c00); }
  .preview-note { margin: 0.5rem 0 0; font-size: 0.75rem; color: var(--text-secondary, #495057); }
</style>
