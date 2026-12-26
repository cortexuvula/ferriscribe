<script lang="ts">
  import { audio } from '../stores/audio.svelte';
  import { translation } from '../stores/translation.svelte';
  import { formatDuration } from '../utils/format';
  import { audioHealthAlert } from '../utils/audioHealth';
  import Waveform from './Waveform.svelte';
  import OfflineRecordBanner from './OfflineRecordBanner.svelte';

  interface Props {
    onStart?: () => void;
    onStop?: () => void;
    onNewRecording?: () => void;
    onopenSettings?: (target: 'models' | 'audio') => void;
  }
  const { onStart, onStop, onNewRecording, onopenSettings = () => {} }: Props = $props();

  const translationCapturing = $derived(translation.captureActive);

  function handleStart() {
    if (audio.busy || translationCapturing) return;
    if (onStart) {
      onStart();
    } else {
      audio.startRecording();
    }
  }

  function handleStop() {
    if (audio.busy) return;
    if (onStop) {
      onStop();
    } else {
      audio.stop();
    }
  }

  function handleNew() {
    if (audio.busy) return;
    if (onNewRecording) {
      onNewRecording();
    } else {
      audio.reset();
    }
  }
</script>

<div class="recording-header">
  {#if audio.state.error}
    <div class="error-banner">
      <span class="error-text">{audio.state.error}</span>
      <button class="error-dismiss" onclick={() => audio.reset()}>Dismiss</button>
    </div>
  {/if}

  <OfflineRecordBanner {onopenSettings} />

  {#if audio.state.state === 'recording' || audio.state.state === 'paused'}
    {@const healthAlert = audioHealthAlert(audio.state.health)}
    {#if healthAlert}
      <div class="health-banner {healthAlert.level}" role="alert">
        <span class="health-text">{healthAlert.message}</span>
        <button class="health-settings" onclick={() => onopenSettings('audio')}>
          Audio settings
        </button>
      </div>
    {/if}
  {/if}

  <div class="controls-row">
    <div class="timer">
      {formatDuration(audio.state.elapsed)}
    </div>

    <div class="controls">
      {#if audio.state.state === 'idle'}
        <button
          class="btn btn-record"
          onclick={handleStart}
          disabled={audio.busy || translationCapturing}
          title={translationCapturing
            ? 'A translation capture is in progress — stop it in the Translate tab first'
            : 'Record (Space)'}
        >
          <span class="btn-icon">●</span> Record
        </button>
      {:else if audio.state.state === 'recording'}
        <button class="btn btn-pause" onclick={() => audio.pause()} disabled={audio.busy}>
          <span class="btn-icon">⏸</span> Pause
        </button>
        <button class="btn btn-stop" onclick={handleStop} disabled={audio.busy} title="Stop (Space)">
          <span class="btn-icon">■</span> Stop
        </button>
        <button class="btn btn-cancel" onclick={() => audio.cancel()} disabled={audio.busy}>
          <span class="btn-icon">✕</span> Cancel
        </button>
      {:else if audio.state.state === 'paused'}
        <button class="btn btn-resume" onclick={() => audio.resume()} disabled={audio.busy}>
          <span class="btn-icon">▶</span> Resume
        </button>
        <button class="btn btn-stop" onclick={handleStop} disabled={audio.busy} title="Stop (Space)">
          <span class="btn-icon">■</span> Stop
        </button>
        <button class="btn btn-cancel" onclick={() => audio.cancel()} disabled={audio.busy}>
          <span class="btn-icon">✕</span> Cancel
        </button>
      {:else if audio.state.state === 'stopped'}
        <button class="btn btn-new" onclick={handleNew} disabled={audio.busy} title="Record (Space)">
          <span class="btn-icon">+</span> New Recording
        </button>
      {/if}
    </div>
  </div>

  <div class="waveform-container">
    <Waveform />
  </div>
</div>

<style>
  .recording-header {
    background-color: var(--bg-secondary);
    border-bottom: 1px solid var(--border);
    padding: 16px;
    flex-shrink: 0;
  }

  .error-banner {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 8px 12px;
    margin-bottom: 12px;
    background-color: var(--danger-bg);
    border: 1px solid var(--danger);
    border-radius: var(--radius-md);
    font-size: 13px;
    color: var(--danger-text);
  }

  .error-text {
    flex: 1;
  }

  .error-dismiss {
    padding: 2px 8px;
    border-radius: var(--radius-sm);
    font-size: 12px;
    color: var(--danger-text);
    border: 1px solid var(--danger);
    background: transparent;
    cursor: pointer;
  }

  .error-dismiss:hover {
    background-color: var(--danger-solid);
    border-color: var(--danger-solid);
    color: var(--text-inverse);
  }

  /* Capture-health watchdog banner (dead stream, silent mic, signal lost). */
  .health-banner {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 8px 12px;
    margin-bottom: 12px;
    border-radius: var(--radius-md);
    font-size: 13px;
  }

  .health-banner.warning {
    background: var(--warning-bg);
    border: 1px solid color-mix(in srgb, var(--warning) 35%, transparent);
    color: var(--text-primary);
  }

  .health-banner.danger {
    background: var(--danger-bg);
    border: 1px solid color-mix(in srgb, var(--danger) 35%, transparent);
    color: var(--text-primary);
  }

  .health-text {
    flex: 1;
  }

  .health-settings {
    flex-shrink: 0;
    padding: 2px 8px;
    border-radius: var(--radius-sm);
    font-size: 12px;
    color: var(--text-secondary);
    border: 1px solid var(--border);
    background: transparent;
    cursor: pointer;
  }

  .health-settings:hover {
    background-color: var(--bg-hover);
    color: var(--text-primary);
  }

  .controls-row {
    display: flex;
    align-items: center;
    gap: 16px;
    margin-bottom: 12px;
  }

  .timer {
    font-family: var(--font-mono);
    font-size: 28px;
    font-weight: 600;
    color: var(--text-primary);
    min-width: 90px;
  }

  .controls {
    display: flex;
    gap: 8px;
    flex-wrap: wrap;
  }

  .btn {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 8px 16px;
    border-radius: var(--radius-md);
    font-size: 13px;
    font-weight: 500;
    transition: background-color 0.15s ease, border-color 0.15s ease, color 0.15s ease, opacity 0.15s ease;
  }

  .btn-icon {
    font-size: 12px;
  }

  .btn-record {
    background-color: var(--danger-solid);
    color: var(--text-inverse);
  }

  .btn-record:hover:not(:disabled) {
    background-color: var(--danger-solid-hover);
  }

  .btn:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  .btn-pause {
    background-color: var(--warning-solid);
    color: var(--text-inverse);
  }

  .btn-pause:hover:not(:disabled) {
    background-color: var(--warning-solid-hover);
  }

  .btn-stop {
    background-color: var(--bg-tertiary);
    color: var(--text-primary);
    border: 1px solid var(--border);
  }

  .btn-stop:hover:not(:disabled) {
    background-color: var(--bg-hover);
  }

  .btn-resume {
    background-color: var(--success-solid);
    color: var(--text-inverse);
  }

  .btn-resume:hover:not(:disabled) {
    background-color: var(--success-solid-hover);
  }

  .btn-cancel {
    background-color: transparent;
    color: var(--danger-text);
    border: 1px solid var(--danger);
  }

  .btn-cancel:hover:not(:disabled) {
    background-color: var(--danger-solid);
    border-color: var(--danger-solid);
    color: var(--text-inverse);
  }

  .btn-new {
    background-color: var(--accent-solid);
    color: var(--text-inverse);
  }

  .btn-new:hover:not(:disabled) {
    background-color: var(--accent-solid-hover);
  }

  .waveform-container {
    background-color: var(--bg-tertiary);
    border-radius: var(--radius-md);
    overflow: hidden;
  }
</style>
