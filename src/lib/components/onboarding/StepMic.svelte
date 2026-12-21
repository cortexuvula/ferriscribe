<script lang="ts">
  import { onMount } from 'svelte';
  import { settings } from '../../stores/settings.svelte';
  import {
    listAudioDevices,
    runMicrophoneProbe,
    type MicrophoneProbeResult,
  } from '../../api/audio';
  import { formatError } from '../../types/errors';
  import type { AudioDevice } from '../../types';

  interface Props {
    onNext: () => void;
    onBack: () => void;
    onSkip: () => void;
  }
  const { onNext, onBack, onSkip }: Props = $props();

  let devices = $state<AudioDevice[]>([]);
  let devicesLoading = $state(true);
  let devicesError = $state<string | null>(null);
  let selectedDevice = $state<string>(settings.state.input_device ?? '');

  let probing = $state(false);
  let probeResult = $state<MicrophoneProbeResult | null>(null);
  let probeError = $state<string | null>(null);

  let saving = $state(false);
  let saveError = $state<string | null>(null);

  let disposed = false;

  async function loadDevices() {
    devicesLoading = true;
    devicesError = null;
    try {
      const list = await listAudioDevices();
      if (disposed) return;
      devices = list.filter((d) => d.is_input !== false);
    } catch (e) {
      if (disposed) return;
      devicesError = formatError(e);
    } finally {
      if (!disposed) devicesLoading = false;
    }
  }

  onMount(() => {
    disposed = false;
    void loadDevices();
    return () => {
      disposed = true;
    };
  });

  function handleDeviceChange() {
    probeResult = null;
    probeError = null;
  }

  async function handleProbe() {
    if (probing || saving) return;
    probing = true;
    probeResult = null;
    probeError = null;
    try {
      const res = await runMicrophoneProbe(selectedDevice || null);
      if (!disposed) probeResult = res;
    } catch (e) {
      if (!disposed) probeError = formatError(e);
    } finally {
      if (!disposed) probing = false;
    }
  }

  function dbfs(rms: number): string {
    return rms > 0 ? `${(20 * Math.log10(rms)).toFixed(1)} dBFS` : 'digital silence';
  }

  const peakPercent = $derived(
    probeResult ? Math.max(0, Math.min(100, Math.round(probeResult.peak * 100))) : 0,
  );

  async function saveAndNext() {
    if (saving || probing) return;
    saving = true;
    saveError = null;
    try {
      const nextValue = selectedDevice || null;
      if (nextValue !== settings.state.input_device) {
        await settings.updateField('input_device', nextValue);
      }
      onNext();
    } catch (e) {
      saveError = formatError(e);
    } finally {
      saving = false;
    }
  }
</script>

<h2>Microphone check</h2>
<p class="hint">
  Choose your microphone and run a 1-second test now so OS microphone permission
  is granted and you know your audio signal is live before your first encounter.
</p>

<div class="field">
  <div class="label-row">
    <label for="ob-mic-select">Input device</label>
    <button
      type="button"
      class="btn-refresh"
      onclick={loadDevices}
      disabled={devicesLoading || probing || saving}
    >
      {devicesLoading ? 'Refreshing…' : 'Refresh devices'}
    </button>
  </div>
  <select
    id="ob-mic-select"
    bind:value={selectedDevice}
    onchange={handleDeviceChange}
    disabled={devicesLoading || probing || saving}
  >
    {#if devicesLoading}
      <option value="">Loading microphones…</option>
    {:else}
      <option value="">System Default</option>
      {#each devices as device (device.name)}
        <option value={device.name}>
          {device.name}{device.is_default ? ' (Default)' : ''}
        </option>
      {/each}
    {/if}
  </select>
  {#if devicesError}
    <p class="callout callout-danger" role="alert">
      Could not list microphones: {devicesError}
    </p>
  {/if}
</div>

<div class="probe-box">
  <div class="probe-row">
    <button
      type="button"
      class="btn-test"
      onclick={handleProbe}
      disabled={probing || devicesLoading || saving}
    >
      {probing ? 'Listening… (~1 s)' : 'Test microphone'}
    </button>
    <span class="probe-hint">Speak normally during the test to verify input level.</span>
  </div>

  {#if probeError}
    <p class="callout callout-danger" role="alert">
      Microphone test failed: {probeError}
    </p>
  {:else if probeResult}
    {#if probeResult.is_silent}
      <div class="callout callout-danger" role="alert">
        <strong>No signal detected</strong> ({dbfs(probeResult.rms)}). Check that the
        microphone is connected, unmuted, and allowed in your OS privacy settings.
      </div>
    {:else}
      <div class="callout callout-success" role="status">
        <div class="meter-header">
          <strong>Signal detected</strong>
          <span>Peak {peakPercent}% · {dbfs(probeResult.rms)}</span>
        </div>
        <div class="meter-track" aria-hidden="true">
          <div class="meter-fill" style:width={`${Math.max(4, peakPercent)}%`}></div>
        </div>
      </div>
    {/if}
  {/if}
</div>

{#if saveError}
  <p class="callout callout-danger" role="alert">Could not save microphone selection: {saveError}</p>
{/if}

<div class="actions">
  <button type="button" class="btn-back" onclick={onBack} disabled={saving || probing}>← Back</button>
  <div class="actions-right">
    <button type="button" class="btn-skip" onclick={onSkip} disabled={saving || probing}>Skip for now</button>
    <button type="button" class="btn-primary" onclick={saveAndNext} disabled={saving || probing}>
      {saving ? 'Saving…' : 'Next →'}
    </button>
  </div>
</div>

<style>
  h2 { font-size: 18px; font-weight: 600; margin: 0 0 4px; color: var(--text-primary); }
  .hint { font-size: 13px; color: var(--text-secondary); margin: 0 0 16px; line-height: 1.5; }
  .field { display: flex; flex-direction: column; gap: 6px; margin-bottom: 14px; }
  .label-row {
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: 8px;
  }
  label {
    font-size: 11px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--text-secondary);
  }
  .btn-refresh {
    font-size: 12px;
    color: var(--accent);
    background: none;
    border: none;
    cursor: pointer;
    text-decoration: underline;
    padding: 2px 4px;
  }
  .btn-refresh:hover:not(:disabled) { color: var(--accent-hover); }
  select {
    height: 36px;
    padding: 0 28px 0 10px;
    font-size: 13px;
    color: var(--text-primary);
    background-color: var(--bg-input);
    border: 1px solid var(--border-input);
    border-radius: var(--radius-sm);
    cursor: pointer;
  }
  .probe-box {
    display: flex;
    flex-direction: column;
    gap: 10px;
    padding: 12px 14px;
    background-color: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    margin-bottom: 14px;
  }
  .probe-row {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 10px;
  }
  .btn-test {
    flex-shrink: 0;
    padding: 7px 14px;
    font-size: 13px;
    font-weight: 600;
    color: var(--text-primary);
    background-color: var(--bg-card);
    border: 1px solid var(--border-input);
    border-radius: var(--radius-sm);
    cursor: pointer;
  }
  .btn-test:hover:not(:disabled) {
    background-color: var(--bg-hover);
    border-color: var(--accent);
  }
  .probe-hint {
    font-size: 12px;
    color: var(--text-secondary);
  }
  .callout {
    margin: 0;
    padding: 9px 12px;
    border-radius: var(--radius-sm);
    font-size: 12px;
    line-height: 1.45;
  }
  .callout-danger {
    color: var(--danger-text);
    background-color: var(--danger-bg);
    border: 1px solid color-mix(in srgb, var(--danger) 40%, var(--border));
  }
  .callout-success {
    color: var(--success-text);
    background-color: var(--success-bg);
    border: 1px solid color-mix(in srgb, var(--success) 40%, var(--border));
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .meter-header {
    display: flex;
    flex-wrap: wrap;
    justify-content: space-between;
    gap: 6px;
  }
  .meter-track {
    width: 100%;
    height: 6px;
    background-color: var(--bg-primary);
    border-radius: 3px;
    overflow: hidden;
  }
  .meter-fill {
    height: 100%;
    background-color: var(--success-solid);
    border-radius: 3px;
    transition: width 0.2s ease;
  }
  .actions {
    display: flex;
    flex-wrap: wrap;
    justify-content: space-between;
    align-items: center;
    gap: 10px;
    margin-top: 18px;
  }
  .actions-right {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 10px;
  }
  .btn-back {
    padding: 8px 14px;
    font-size: 13px;
    font-weight: 500;
    color: var(--text-primary);
    background-color: transparent;
    border: 1px solid var(--border-input);
    border-radius: var(--radius-sm);
    cursor: pointer;
  }
  .btn-back:hover:not(:disabled) {
    background-color: var(--bg-hover);
    border-color: var(--accent);
  }
  .btn-skip {
    padding: 6px 10px;
    font-size: 12px;
    color: var(--text-secondary);
    background: none;
    border: none;
    cursor: pointer;
    text-decoration: underline;
  }
  .btn-skip:hover:not(:disabled) { color: var(--text-primary); }
  .btn-primary {
    padding: 8px 20px;
    font-size: 13px;
    font-weight: 600;
    color: var(--text-inverse);
    background-color: var(--accent-solid);
    border: none;
    border-radius: var(--radius-sm);
    cursor: pointer;
  }
  .btn-primary:hover:not(:disabled) { background-color: var(--accent-solid-hover); }
</style>
