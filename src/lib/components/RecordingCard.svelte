<script lang="ts">
  import type { RecordingSummary } from '../types';
  import { formatDate, formatDuration, formatTokensPerSecond } from '../utils/format';

  interface Props {
    recording: RecordingSummary;
    selected?: boolean;
    retrying?: boolean;
    onClick?: () => void;
    onDelete?: (() => void) | null;
    onRetry?: (() => void) | null;
  }

  const { recording, selected = false, retrying = false, onClick = () => {}, onDelete = null, onRetry = null }: Props = $props();

  function statusIcon(status: RecordingSummary['status']): string {
    switch (status.status) {
      case 'completed':   return '✓';
      case 'processing':  return '⟳';
      case 'failed':      return '✗';
      default:            return '—';
    }
  }

  function statusColor(status: RecordingSummary['status']): string {
    switch (status.status) {
      case 'completed':  return 'var(--success-text)';
      case 'processing': return 'var(--warning-text)';
      case 'failed':     return 'var(--danger-text)';
      default:           return 'var(--text-secondary)';
    }
  }

  function statusLabel(status: RecordingSummary['status']): string {
    switch (status.status) {
      case 'completed':  return 'Completed';
      case 'processing': return 'Processing';
      case 'failed':     return 'Failed';
      default:           return 'Pending';
    }
  }

  const displayName = $derived(recording.patient_name ?? recording.filename);
  const tpsLabel = $derived(formatTokensPerSecond(recording.tokens_per_second));
  const ariaLabel = $derived(
    `Recording: ${displayName}, ${statusLabel(recording.status)}` +
      (tpsLabel ? `, ${tpsLabel} generation speed` : '')
  );
</script>

<div class="recording-card" class:selected>
  <button
    type="button"
    class="card-select"
    onclick={onClick}
    aria-label={ariaLabel}
    aria-pressed={selected}
  >
    <span
      class="card-status"
      style="color: {statusColor(recording.status)}"
      aria-hidden="true"
    >
      {statusIcon(recording.status)}
    </span>

    <span class="card-main">
      <span class="card-name truncate">
        {displayName}
      </span>
      <span class="card-meta">
        <span>{formatDate(recording.created_at)}</span>
        <span class="sep">·</span>
        <span>{formatDuration(recording.duration_seconds)}</span>
        {#if tpsLabel}
          <span class="sep">·</span>
          <span title="Latest AI generation speed (tokens/sec)">{tpsLabel}</span>
        {/if}
      </span>
    </span>

    <span class="sr-only">{statusLabel(recording.status)}</span>

    <span class="card-badges" aria-hidden="false">
      {#if recording.has_transcript}
        <span class="badge" role="img" aria-label="Has transcript" title="Transcript">T</span>
      {/if}
      {#if recording.has_soap_note}
        <span class="badge" role="img" aria-label="Has SOAP note" title="SOAP Note">S</span>
      {/if}
      {#if recording.has_referral}
        <span class="badge" role="img" aria-label="Has referral" title="Referral">R</span>
      {/if}
      {#if recording.has_letter}
        <span class="badge" role="img" aria-label="Has letter" title="Letter">L</span>
      {/if}
      {#if recording.has_peer_discussion}
        <span class="badge" role="img" aria-label="Has peer discussion" title="Peer Discussion">PD</span>
      {/if}
      {#if recording.is_remote}
        <span class="badge badge-remote" role="img" aria-label="Synced from remote" title="Synced from another device">☁</span>
      {/if}
    </span>
  </button>

  {#if onRetry || onDelete}
    <div class="card-actions">
      {#if onRetry}
        <button
          class="btn-retry"
          type="button"
          disabled={retrying}
          aria-label="Re-process (Transcribe + SOAP) {displayName}"
          title={retrying ? 'Re-processing in progress…' : 'Re-process (Transcribe + SOAP)'}
          onclick={onRetry}
        >
          ↻
        </button>
      {/if}

      {#if onDelete}
        <button
          class="btn-delete"
          type="button"
          aria-label="Delete {displayName}"
          title="Delete recording"
          onclick={onDelete}
        >
          ×
        </button>
      {/if}
    </div>
  {/if}
</div>

<style>
  .recording-card {
    display: flex;
    align-items: center;
    width: 100%;
    border-bottom: 1px solid var(--border-light);
    transition: background-color 0.1s ease;
    background-color: transparent;
  }

  .recording-card:hover {
    background-color: var(--bg-hover);
  }

  .recording-card.selected {
    background-color: var(--accent-light);
  }

  .card-select {
    display: flex;
    align-items: center;
    gap: 10px;
    flex: 1;
    min-width: 0;
    padding: 10px 12px;
    border: none;
    background: transparent;
    text-align: left;
    cursor: pointer;
    font: inherit;
    color: inherit;
  }

  .card-select:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: -2px;
  }

  .card-actions {
    display: flex;
    align-items: center;
    gap: 4px;
    padding-right: 8px;
    flex-shrink: 0;
  }

  .card-status {
    font-size: 14px;
    width: 18px;
    flex-shrink: 0;
    text-align: center;
  }

  .card-main {
    display: block;
    flex: 1;
    min-width: 0;
  }

  .card-name {
    display: block;
    font-size: 13px;
    font-weight: 500;
    color: var(--text-primary);
    margin-bottom: 2px;
  }

  .card-meta {
    font-size: 11px;
    color: var(--text-secondary);
    display: flex;
    gap: 4px;
  }

  .sep {
    color: var(--border);
  }

  .card-badges {
    display: flex;
    gap: 3px;
    flex-shrink: 0;
  }

  .badge {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    min-width: 18px;
    height: 18px;
    padding: 0 3px;
    border-radius: var(--radius-sm);
    font-size: 10px;
    font-weight: 700;
    background-color: var(--accent-light);
    color: var(--accent-solid);
    border: 1px solid color-mix(in srgb, var(--accent) 50%, transparent);
  }

  .recording-card.selected .badge {
    background-color: var(--bg-card);
    color: var(--text-primary);
    border-color: var(--accent);
  }

  .badge-remote {
    background-color: color-mix(in srgb, var(--info) 15%, transparent);
    color: var(--accent-solid);
    border-color: var(--info);
  }

  .recording-card.selected .badge-remote {
    background-color: var(--bg-card);
    color: var(--accent-solid);
    border-color: var(--info);
  }

  .btn-delete {
    display: none;
    align-items: center;
    justify-content: center;
    width: 22px;
    height: 22px;
    border-radius: var(--radius-sm);
    font-size: 16px;
    font-weight: 600;
    color: var(--text-muted);
    background: transparent;
    flex-shrink: 0;
    transition: color 0.15s ease, background-color 0.15s ease;
  }

  .recording-card:hover .btn-delete,
  .recording-card:focus-within .btn-delete {
    display: inline-flex;
  }

  .btn-delete:hover {
    color: var(--danger-text);
    background-color: var(--danger-bg);
  }

  .btn-delete:focus-visible,
  .btn-retry:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }

  .btn-retry {
    display: none;
    align-items: center;
    justify-content: center;
    width: 22px;
    height: 22px;
    border-radius: var(--radius-sm);
    font-size: 14px;
    font-weight: 600;
    color: var(--text-muted);
    background: transparent;
    flex-shrink: 0;
    transition: color 0.15s ease, background-color 0.15s ease;
  }

  .recording-card:hover .btn-retry,
  .recording-card:focus-within .btn-retry {
    display: inline-flex;
  }

  .btn-retry:hover:not(:disabled) {
    color: var(--accent);
    background-color: color-mix(in srgb, var(--accent) 10%, transparent);
  }

  .btn-retry:disabled {
    opacity: 0.4;
    cursor: not-allowed;
  }
</style>
