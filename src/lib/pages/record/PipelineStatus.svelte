<script lang="ts">
  import { pipeline, type PipelineStage } from '../../stores/pipeline.svelte';
  import { generationProgressText } from '../../utils/generationStats';
  import { formatTokensPerSecond } from '../../utils/format';
  import { resolveIcdCodes, billingCodesLabel } from '../../icd';
  import { icd9 as icd9Store } from '../../stores/icd9.svelte';
  import { settings } from '../../stores/settings.svelte';
  import { sanitizedErr } from '../../utils/sanitizedErr';
  import IcdCodeList from '../../components/IcdCodeList.svelte';
  import type { GenerationProgressStats, Recording } from '../../types';

  type CopyStatus = 'idle' | 'copying' | 'copied';

  interface Props {
    copyStatus?: CopyStatus;
    soapNoteText?: string | null;
    /** The pipeline recording's metadata — carries the structured
     *  `icd_codes` (new-format recordings keep the note body code-free). */
    metadata?: Recording['metadata'] | null;
    /** Throughput of the most recent AI generation for this recording
     *  (tokens/sec, from `metadata.generation_stats`); null hides it. */
    tokensPerSecond?: number | null;
    regenerating?: boolean;
    /** Live streaming stats while regenerating SOAP from RecordTab. */
    regenerateProgress?: GenerationProgressStats | null;
    /** True while a user-initiated regenerate cancellation is unwinding. */
    regenerateCancelling?: boolean;
    retryingSave?: boolean;
    onCancel: () => void;
    /** Cancel an active RecordTab SOAP regeneration. */
    onCancelRegenerate?: () => void;
    onRetry: () => void;
    /** Retry Save Draft — persists a held (preservation_failed) output WITHOUT
     *  re-running inference/full pipeline. Distinct from `onRetry` (full retry). */
    onRetrySave: () => void;
    onCopySoap: () => Promise<void> | void;
    onSpeedRead: () => void;
    onRegenerate: () => void;
    /** Dismiss a terminal pipeline card and start a fresh encounter (enables
     *  uploading another audio file or starting a new recording). */
    onNewEncounter?: () => void;
  }
  let {
    copyStatus = $bindable<CopyStatus>('idle'),
    soapNoteText,
    metadata = null,
    tokensPerSecond = null,
    regenerating = false,
    regenerateProgress = null,
    regenerateCancelling = false,
    retryingSave = false,
    onCancel,
    onCancelRegenerate,
    onRetry,
    onRetrySave,
    onCopySoap,
    onSpeedRead,
    onRegenerate,
    onNewEncounter,
  }: Props = $props();

  // Billing codes for the completed note: from `metadata.icd_codes` when
  // present, otherwise mined from the note text (legacy recordings).
  // Reads synchronously from the reactive validation cache; `$effect` below
  // populates ICD-10/ICD-11 validations via Rust `validate_icd_codes`.
  const icdCodes = $derived(
    resolveIcdCodes(
      metadata,
      soapNoteText ?? null,
      icd9Store.codeSet,
      settings.state.icd_version,
      icd9Store.descriptions,
      icd9Store.validationCache ?? null,
    )
  );

  $effect(() => {
    void icd9Store.ensureValidated?.(
      icdCodes.map((c) => ({ code: c.bare, kind: c.kind ?? 'icd9' })),
      'pipeline',
    );
  });

  function transcriptionStageLabel(subStage: string | null | undefined): string {
    switch (subStage) {
      case 'waiting': return 'Waiting for transcription server (busy)…';
      case 'loading': return 'Loading speech model...';
      case 'transcribing': return 'Transcribing audio...';
      case 'diarizing': return 'Identifying speakers...';
      case 'refining': return 'Refining speaker turns...';
      case 'correcting': return 'Applying medical vocabulary...';
      default: return 'Transcribing audio...';
    }
  }

  function stageLabel(stage: PipelineStage, transcriptionStage?: string | null): string {
    switch (stage) {
      case 'transcribing': return transcriptionStageLabel(transcriptionStage);
      case 'generating_soap': return 'Generating SOAP note...';
      case 'completed': return 'SOAP note ready';
      case 'cancelled': return 'Processing cancelled';
      case 'failed': return 'Pipeline failed';
      case 'draft_retained': return 'SOAP not applied — saved as a review draft';
      case 'preservation_failed': return 'SOAP could not be saved';
      default: return '';
    }
  }

  // Live clock for the pipeline-elapsed counter. Ticks once per second while
  // a pipeline is in flight, then stops so we don't burn a timer forever.
  // Narrowed to a boolean `$derived` so 500ms progress ticks replacing
  // `pipeline.state.current` don't tear down and recreate the 1s interval.
  let nowMs = $state(Date.now());
  const isRunning = $derived(
    pipeline.state.current !== null && pipeline.state.current.finishedAt === null,
  );
  $effect(() => {
    if (!isRunning) return;
    nowMs = Date.now();
    const id = setInterval(() => { nowMs = Date.now(); }, 1000);
    return () => clearInterval(id);
  });

  function formatPipelineElapsed(ms: number): string {
    const secs = Math.max(0, Math.floor(ms / 1000));
    const m = Math.floor(secs / 60);
    const s = secs % 60;
    return m > 0 ? `${m}m ${s}s` : `${s}s`;
  }

  // "42.3 tok/s" or '' when no generation stat is available (imported
  // recordings, failed generations).
  const tpsLabel = $derived(formatTokensPerSecond(tokensPerSecond));
</script>

{#if pipeline.state.current}
  <div class="pipeline-status">
    <div class="pipeline-stages">
      <div class="stage" class:active={pipeline.state.current.stage === 'transcribing'} class:done={['generating_soap', 'completed'].includes(pipeline.state.current.stage)}>
        {#if pipeline.state.current.stage === 'transcribing'}
          <span class="spinner"></span>
        {:else if ['generating_soap', 'completed'].includes(pipeline.state.current.stage)}
          <span class="stage-check">✓</span>
        {:else}
          <span class="stage-dot">○</span>
        {/if}
        Transcribe
      </div>
      <span class="stage-arrow">→</span>
      <div class="stage" class:active={pipeline.state.current.stage === 'generating_soap'} class:done={pipeline.state.current.stage === 'completed'}>
        {#if pipeline.state.current.stage === 'generating_soap'}
          <span class="spinner"></span>
        {:else if pipeline.state.current.stage === 'completed'}
          <span class="stage-check">✓</span>
        {:else}
          <span class="stage-dot">○</span>
        {/if}
        SOAP Note
      </div>
      <span class="stage-arrow">→</span>
      <div class="stage" class:done={pipeline.state.current.stage === 'completed'}>
        {#if pipeline.state.current.stage === 'completed'}
          <span class="stage-check">✓</span>
        {:else}
          <span class="stage-dot">○</span>
        {/if}
        Done
      </div>
    </div>

    <p class="pipeline-label">
      {pipeline.state.current.stage === 'generating_soap' && pipeline.state.current.progress === null
        ? pipeline.state.current.statusText || 'Generating SOAP note...'
        : stageLabel(pipeline.state.current.stage, pipeline.state.current.transcriptionStage)}
    </p>

    {#if pipeline.state.current.stage === 'generating_soap' && pipeline.state.current.progress}
      <p class="pipeline-progress">{generationProgressText(pipeline.state.current.progress)}</p>
    {:else if pipeline.state.current.stage === 'completed' && regenerating && (regenerateCancelling || regenerateProgress)}
      <p class="pipeline-progress">
        {regenerateCancelling
          ? 'Cancelling…'
          : regenerateProgress
            ? generationProgressText(regenerateProgress)
            : ''}
      </p>
    {/if}

    <p class="pipeline-elapsed">
      {#if pipeline.state.current.finishedAt !== null}
        {#if pipeline.state.current.stage === 'completed'}
          Processing took {formatPipelineElapsed(pipeline.state.current.finishedAt - pipeline.state.current.startedAt)}{tpsLabel ? ` · ${tpsLabel}` : ''}
        {:else}
          Stopped after {formatPipelineElapsed(pipeline.state.current.finishedAt - pipeline.state.current.startedAt)}
        {/if}
      {:else}
        Elapsed {formatPipelineElapsed(nowMs - pipeline.state.current.startedAt)}
      {/if}
    </p>

    {#if pipeline.state.current.warning}
      <p class="pipeline-warning">{pipeline.state.current.warning}</p>
    {/if}

    {#if ['transcribing', 'generating_soap'].includes(pipeline.state.current.stage)}
      <div class="post-actions">
        <button class="btn-secondary" onclick={onCancel}>Cancel</button>
      </div>
    {/if}

    {#if pipeline.state.current.stage === 'completed'}
      <div class="post-actions">
        <button class="btn-secondary" onclick={onSpeedRead} disabled={regenerating}>Speed Read</button>
        <button
          class="btn-secondary"
          onclick={onRegenerate}
          disabled={regenerating}
          title="Generate SOAP (Cmd+Enter) — regenerate using the current Patient Context (keeps the transcript)"
        >
          {#if regenerating}<span class="spinner"></span>{/if}
          {regenerating ? 'Regenerating…' : 'Regenerate'}
        </button>
        {#if regenerating && onCancelRegenerate}
          <button
            class="btn-secondary"
            onclick={onCancelRegenerate}
            disabled={regenerateCancelling}
            aria-label={regenerateCancelling ? 'Cancelling SOAP regeneration' : 'Cancel SOAP regeneration'}
          >
            {regenerateCancelling ? 'Cancelling…' : 'Cancel'}
          </button>
        {/if}
        <button
          class="btn-primary"
          onclick={onCopySoap}
          disabled={copyStatus !== 'idle' || regenerating}
        >
          {copyStatus === 'copying' ? 'Copying…' : copyStatus === 'copied' ? 'Copied!' : 'Copy SOAP Note'}
        </button>
        {#if onNewEncounter}
          <button class="btn-secondary" onclick={onNewEncounter} disabled={regenerating}>
            New Encounter
          </button>
        {/if}
      </div>

      {#if icdCodes.length > 0}
        <div class="icd-codes">
          <IcdCodeList codes={icdCodes} label={billingCodesLabel(settings.state.icd_version, icdCodes)} />
        </div>
      {/if}
    {/if}

    {#if pipeline.state.current.stage === 'cancelled'}
      <div class="post-actions">
        <button class="btn-secondary" onclick={onRetry}>Retry</button>
        {#if onNewEncounter}
          <button class="btn-secondary" onclick={onNewEncounter}>New Encounter</button>
        {/if}
      </div>
    {/if}

    {#if pipeline.state.current.stage === 'failed'}
      <div class="error-text">
        {pipeline.state.current.error ? sanitizedErr(pipeline.state.current.error) : 'Processing failed'}
      </div>
      <div class="post-actions">
        <button class="btn-primary" onclick={onRetry}>Retry</button>
        {#if onNewEncounter}
          <button class="btn-secondary" onclick={onNewEncounter}>New Encounter</button>
        {/if}
      </div>
    {/if}

    {#if pipeline.state.current.stage === 'draft_retained'}
      <div class="pipeline-warning">
        Your edits were kept — the generated SOAP note was saved as an encrypted draft for review.
      </div>
      {#if onNewEncounter}
        <div class="post-actions">
          <button class="btn-secondary" onclick={onNewEncounter}>New Encounter</button>
        </div>
      {/if}
    {/if}

    {#if pipeline.state.current.stage === 'preservation_failed'}
      <div class="error-text">
        The generated note could not be saved to the encrypted store and is held in this session — Retry Save Draft keeps this output without re-running the AI pipeline.
      </div>
      <div class="post-actions">
        <button class="btn-primary" onclick={onRetrySave} disabled={retryingSave}>
          {#if retryingSave}<span class="spinner"></span>{/if}
          {retryingSave ? 'Saving Draft…' : 'Retry Save Draft'}
        </button>
        {#if onNewEncounter}
          <button class="btn-secondary" onclick={onNewEncounter} disabled={retryingSave}>
            New Encounter
          </button>
        {/if}
      </div>
    {/if}
  </div>
{/if}

<style>
  .pipeline-status {
    text-align: center;
    max-width: 500px;
  }

  .pipeline-stages {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: center;
    gap: 12px;
    margin-bottom: 16px;
  }

  .stage {
    display: flex;
    align-items: center;
    gap: 6px;
    font-size: 13px;
    font-weight: 500;
    color: var(--text-muted);
    transition: color 0.2s ease;
  }

  .stage.active {
    color: var(--accent);
  }

  .stage.done {
    color: var(--success-text);
  }

  .stage-arrow {
    color: var(--text-muted);
    font-size: 14px;
  }

  .stage-check {
    color: var(--success-text);
    font-size: 14px;
  }

  .stage-dot {
    color: var(--text-muted);
    font-size: 12px;
  }

  .pipeline-label {
    font-size: 15px;
    font-weight: 500;
    color: var(--text-primary);
    margin-bottom: 4px;
  }

  .pipeline-elapsed {
    font-size: 13px;
    color: var(--text-secondary);
    font-variant-numeric: tabular-nums;
    margin-bottom: 8px;
  }

  .pipeline-progress {
    font-size: 13px;
    color: var(--text-secondary);
    font-variant-numeric: tabular-nums;
    margin: 0 0 4px;
  }

  .pipeline-warning {
    font-size: 13px;
    color: var(--warning-text);
    background-color: var(--warning-bg);
    padding: 6px 12px;
    border-radius: var(--radius-sm);
    margin-bottom: 8px;
  }

  .post-actions {
    margin-top: 16px;
    margin-bottom: 8px;
    display: flex;
    gap: 10px;
    justify-content: center;
    flex-wrap: wrap;
  }

  .btn-primary {
    display: inline-flex;
    align-items: center;
    gap: 8px;
    padding: 10px 24px;
    background-color: var(--accent-solid, var(--accent));
    color: var(--text-inverse, #ffffff);
    border-radius: var(--radius-md);
    font-size: 14px;
    font-weight: 500;
    transition: background-color 0.15s ease;
  }

  .btn-primary:hover:not(:disabled) {
    background-color: var(--accent-solid-hover, var(--accent-hover));
  }

  .btn-primary:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }

  .btn-secondary {
    display: inline-flex;
    align-items: center;
    gap: 8px;
    padding: 10px 24px;
    background-color: transparent;
    color: var(--text-primary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    font-size: 14px;
    font-weight: 500;
    transition: background-color 0.15s ease, border-color 0.15s ease;
    cursor: pointer;
  }

  .btn-secondary:hover:not(:disabled) {
    background-color: var(--bg-hover);
    border-color: var(--accent);
  }

  .spinner {
    display: inline-block;
    width: 14px;
    height: 14px;
    border: 2px solid var(--border);
    border-top-color: var(--accent);
    border-radius: 50%;
    animation: spin 0.6s linear infinite;
  }

  @keyframes spin {
    to { transform: rotate(360deg); }
  }

  .error-text {
    margin-top: 8px;
    padding: 8px 12px;
    border-radius: var(--radius-sm);
    background-color: var(--danger-bg);
    color: var(--danger-text);
    font-size: 13px;
  }

  .icd-codes {
    margin-top: 12px;
    display: flex;
    justify-content: center;
  }
</style>
