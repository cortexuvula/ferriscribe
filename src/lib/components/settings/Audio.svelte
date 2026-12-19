<script lang="ts">
  import { onMount, onDestroy } from 'svelte';
  import { settings } from '../../stores/settings.svelte';
  import { listAudioDevices } from '../../api/audio';
  import { listWhisperModels, listPyannoteModels, downloadModel, deleteModel, type DownloadableModel as WhisperModelInfo } from '../../api/models';
  import { reinitProviders } from '../../api/chat';
  import { listen, type UnlistenFn } from '@tauri-apps/api/event';
  import { cohereSupportsLanguage, type AudioDevice } from '../../types';
  import { remoteStt } from '../../stores/remoteStt.svelte';
  import TranscriptionLanguage from './sections/TranscriptionLanguage.svelte';
  import Callout from './Callout.svelte';
  import AudioInputSection from './AudioInputSection.svelte';
  import CohereLocalSection from './CohereLocalSection.svelte';
  import WhisperLocalSection from './WhisperLocalSection.svelte';
  import SttRemoteSection from './SttRemoteSection.svelte';
  import DiarizationModelsSection from './DiarizationModelsSection.svelte';
  import { toasts } from '../../stores/toasts.svelte';
  import { confirmDialog } from '../../stores/confirm.svelte';
  import { formatError } from '../../types/errors';
  import { sanitizedErr } from '../../utils/sanitizedErr';
  import { partitionDiarizationModels } from '../../utils/diarizationModels';

  let audioDevices = $state<AudioDevice[]>([]);
  let devicesLoading = $state(false);
  let devicesError = $state('');
  let whisperError = $state('');
  let speakerError = $state('');
  let modelActionError = $state('');
  let whisperModels = $state<WhisperModelInfo[]>([]);
  let pyannoteModels = $state<WhisperModelInfo[]>([]);
  const diarizationPartition = $derived(partitionDiarizationModels(pyannoteModels));
  // Mirrors the backend's supports_diarization(): either the complete
  // Community-1 (VBx) pack OR all legacy pyannote 3.0 models on disk.
  // The diarize toggle and max-speakers control are disabled until this
  // is true — flipping them without models would only ever produce the
  // "models missing" warning.
  const diarizationSupported = $derived(diarizationPartition.supported);
  const speakerModelsSummary = $derived(
    diarizationSupported ? 'Speaker models ready' : 'Speaker models needed',
  );
  let modelsRefreshing = $state(false);
  let downloadingModels = $state<Set<string>>(new Set());
  let downloadProgress = $state<Record<string, { downloaded: number; total: number }>>({});
  let sttMode = $state<'local' | 'remote'>((settings.state.stt_mode as 'local' | 'remote') ?? 'local');
  $effect(() => { sttMode = (settings.state.stt_mode as 'local' | 'remote') ?? 'local'; });
  let progressUnlisten: UnlistenFn | null = null;

  /** Whether the engine that will transcribe this room's recordings is
   *  Cohere: locally, or remotely through the identity the remote section
   *  publishes — an explicit choice (a Cohere one from the moment it is
   *  made, before its save lands) or the paired server's own engine, and
   *  only ever for the server that choice applies to (a saved preference
   *  says nothing about a server the user typed in). Cohere cannot
   *  transcribe every language, so the picker applies its rule to THIS, not
   *  to the raw saved setting. */
  const cohereTranscribes = $derived(
    settings.state.stt_mode === 'local'
      ? settings.state.local_stt_engine === 'cohere'
      : remoteStt.effectiveEngine === 'cohere',
  );

  async function handleSttModeChange() {
    try { await settings.updateField('stt_mode', sttMode); }
    catch { sttMode = (settings.state.stt_mode as 'local' | 'remote') ?? 'local'; return; }
    try { await reinitProviders(); }
    catch (err) { modelActionError = `Could not apply transcription mode: ${formatError(err)}`; }
  }

  async function handleLocalEngineChange(e: Event) {
    const engine = (e.target as HTMLSelectElement).value as 'whisper' | 'cohere';
    if (engine === 'cohere' && !cohereSupportsLanguage(settings.state.language)) {
      modelActionError = 'Choose a supported explicit transcription language before selecting Cohere. Auto-detect and Hindi are unavailable.';
      (e.target as HTMLSelectElement).value = settings.state.local_stt_engine ?? 'whisper';
      return;
    }
    modelActionError = '';
    try { await settings.updateField('local_stt_engine', engine); }
    catch { (e.target as HTMLSelectElement).value = settings.state.local_stt_engine ?? 'whisper'; return; }
    try { await reinitProviders(); }
    catch (err) { modelActionError = `Could not apply local engine: ${formatError(err)}`; }
  }

  async function fetchAudioDevices() {
    devicesLoading = true;
    devicesError = '';
    try {
      audioDevices = await listAudioDevices();
    } catch (e) {
      console.error('Failed to list audio devices:', e);
      audioDevices = [];
      devicesError = `Failed to list audio devices: ${formatError(e)}`;
      toasts.error(`Failed to list audio devices: ${formatError(e)}`);
    } finally {
      devicesLoading = false;
    }
  }

  async function fetchWhisperModels() {
    modelsRefreshing = true;
    whisperError = '';
    try {
      whisperModels = await listWhisperModels();
    } catch (e) {
      console.error('Failed to list whisper models:', e);
      whisperError = `Could not list transcription models: ${formatError(e)}`;
    } finally {
      modelsRefreshing = false;
    }
  }

  async function fetchPyannoteModels() {
    speakerError = '';
    try {
      pyannoteModels = await listPyannoteModels();
    } catch (e) {
      console.error('Failed to list pyannote models:', e);
      speakerError = `Could not list speaker models: ${formatError(e)}`;
    }
  }

  async function downloadModelInternal(modelId: string): Promise<boolean> {
    if (downloadingModels.has(modelId)) return false; // Already downloading
    modelActionError = '';
    downloadingModels = new Set([...downloadingModels, modelId]);
    try {
      await downloadModel(modelId);
      toasts.success(`Downloaded ${modelId}`);
      await Promise.all([fetchWhisperModels(), fetchPyannoteModels()]);
      return true;
    } catch (e) {
      console.error(`Failed to download model ${modelId}:`, e);
      modelActionError = `Could not download ${modelId}: ${formatError(e)}`;
      toasts.error(modelActionError);
      return false;
    } finally {
      // eslint-disable-next-line svelte/prefer-svelte-reactivity -- transient local Set, not reactive state
      const next = new Set(downloadingModels);
      next.delete(modelId);
      downloadingModels = next;
    }
  }

  async function handleDownloadModel(modelId: string): Promise<void> {
    await downloadModelInternal(modelId);
  }

  async function handleDownloadModelPack(modelIds: string[]): Promise<void> {
    for (const modelId of modelIds) {
      const ok = await downloadModelInternal(modelId);
      if (!ok) break;
    }
  }

  async function handleDeleteModel(modelId: string) {
    const entry =
      whisperModels.find((m) => m.id === modelId) ??
      pyannoteModels.find((m) => m.id === modelId);
    const isDiarization = pyannoteModels.some((m) => m.id === modelId) && !whisperModels.some((m) => m.id === modelId);
    const size = entry ? ` (${formatBytes(entry.size_bytes)})` : '';
    const diarizationNote = isDiarization
      ? '\n\nA complete diarization model set (Community-1 or Legacy Pyannote 3.0) is required for speaker labels. Speaker identification is off by default and only uses these models when enabled in Settings — until re-downloaded, transcripts fall back to unlabeled text.'
      : '';
    const ok = await confirmDialog({
      title: 'Delete model?',
      message: `Delete ${modelId}${size} from disk? You can re-download it later.${diarizationNote}`,
      confirmLabel: 'Delete',
      danger: true,
    });
    if (!ok) return;
    modelActionError = '';
    try {
      await deleteModel(modelId);
      toasts.success(`Deleted ${modelId}`);
      await Promise.all([fetchWhisperModels(), fetchPyannoteModels()]);
    } catch (e) {
      console.error(`Failed to delete model ${modelId}:`, e);
      modelActionError = `Could not delete ${modelId}: ${formatError(e)}`;
      toasts.error(modelActionError);
    }
  }

  function formatBytes(bytes: number): string {
    if (bytes < 1024) return `${bytes} B`;
    if (bytes < 1048576) return `${(bytes / 1024).toFixed(0)} KB`;
    if (bytes < 1073741824) return `${(bytes / 1048576).toFixed(0)} MB`;
    return `${(bytes / 1073741824).toFixed(1)} GB`;
  }

  async function handleWhisperModelChange(modelId: string) {
    try { await settings.updateField('whisper_model', modelId); } catch { return; }
    // The provider resolves the whisper model at build time — rebuild it so
    // the new selection (and its context cache) takes effect immediately
    // instead of at the next reinit/restart.
    try {
      await reinitProviders();
    } catch (err) {
      console.error('Failed to reinit providers after whisper model change:', err);
    }
  }

  // Race guard: settings panes mount/unmount on every dialog open. If the
  // component unmounts before the async onMount's listen() resolves,
  // onDestroy runs with progressUnlisten still null and the listener leaks
  // (writing to dead state forever). A late resolution unregisters itself.
  let disposed = false;

  onMount(async () => {
    const results = await Promise.allSettled([
      fetchAudioDevices(),
      fetchWhisperModels(),
      fetchPyannoteModels(),
    ]);
    const labels = ['fetchAudioDevices', 'fetchWhisperModels', 'fetchPyannoteModels'];
    for (const [i, r] of results.entries()) {
      if (r.status === 'rejected') {
        console.error(`Settings init: ${labels[i]} failed:`, r.reason);
      }
    }

    // Listen for model download progress events
    const un = await listen<{ model_id: string; downloaded_bytes: number; total_bytes: number }>(
      'model-download-progress',
      (event) => {
        downloadProgress = {
          ...downloadProgress,
          [event.payload.model_id]: {
            downloaded: event.payload.downloaded_bytes,
            total: event.payload.total_bytes,
          },
        };
      }
    );
    if (disposed) un();
    else progressUnlisten = un;
  });

  onDestroy(() => {
    disposed = true;
    progressUnlisten?.();
  });

  async function handleSampleRateChange(e: Event) {
    const value = parseInt((e.target as HTMLSelectElement).value, 10);
    try { await settings.updateField('sample_rate', value); } catch { return; }
  }

  /** Live drag value — max speakers persists on release, not per tick
   *  (every oninput tick would queue a full-config IPC save). */
  let maxSpeakersDraft = $state(settings.state.max_speakers ?? 3);
  $effect(() => { maxSpeakersDraft = settings.state.max_speakers ?? 3; });

  async function handleMaxSpeakersCommit() {
    try { await settings.updateField('max_speakers', maxSpeakersDraft); }
    catch { maxSpeakersDraft = settings.state.max_speakers ?? 3; }
  }

  async function handleDiarizeToggle(checked: boolean) {
    try {
      await settings.updateField('diarize', checked);
    } catch (err) {
      toasts.error(`Could not save speaker identification setting: ${sanitizedErr(err)}`);
    }
  }

  type DiarizationOptionKey =
    | 'diarization_streaming'
    | 'diarization_llm_refine'
    | 'diarization_role_labels';

  async function handleDiarizationOptionToggle(key: DiarizationOptionKey, checked: boolean) {
    try {
      await settings.updateField(key, checked);
    } catch (err) {
      toasts.error(`Could not save diarization option: ${sanitizedErr(err)}`);
    }
  }
</script>

<section class="settings-section">
  <h3 class="section-title">Recording &amp; Transcription</h3>

  <AudioInputSection {audioDevices} {devicesLoading} />
  {#if devicesError}<Callout kind="danger">{devicesError}</Callout>{/if}
  <TranscriptionLanguage remoteCohere={settings.state.stt_mode === 'remote' && cohereTranscribes} />

  <fieldset class="form-group radio-fieldset">
    <legend class="form-label">Transcription mode</legend>
    <div class="radio-row">
      <label class="radio-label">
        <input
          type="radio"
          bind:group={sttMode}
          value="local"
          onchange={handleSttModeChange}
        /> Local
      </label>
      <label class="radio-label">
        <input
          type="radio"
          bind:group={sttMode}
          value="remote"
          onchange={handleSttModeChange}
        /> Remote
      </label>
    </div>
  </fieldset>

  {#if sttMode === 'local'}
    <div class="form-group">
      <label for="local-stt-engine" class="form-label">Local transcription engine</label>
      <select id="local-stt-engine" value={settings.state.local_stt_engine ?? 'whisper'} onchange={handleLocalEngineChange}>
        <option value="whisper">Whisper (default)</option>
        <option value="cohere">Cohere Transcribe 2.0</option>
      </select>
    </div>
    {#if settings.state.local_stt_engine === 'cohere'}
      <CohereLocalSection />
    {:else}
    <WhisperLocalSection
      {whisperModels}
      {modelsRefreshing}
      downloadingModels={downloadingModels}
      {downloadProgress}
      onModelChange={handleWhisperModelChange}
      onDownload={handleDownloadModel}
      onDelete={handleDeleteModel}
      {formatBytes}
    />
    {/if}
  {:else}
    <SttRemoteSection />
  {/if}

  {#if sttMode !== 'local' || settings.state.local_stt_engine !== 'cohere'}
    <CohereLocalSection cleanupOnly />
  {/if}

  {#if whisperError}<Callout kind="danger">{whisperError}</Callout>{/if}
  {#if speakerError}<Callout kind="danger">{speakerError}</Callout>{/if}
  {#if modelActionError}<Callout kind="danger">{modelActionError}</Callout>{/if}

  <details class="settings-disclosure">
    <summary>
      <span>Advanced transcription</span>
      <span class="disclosure-hint">{speakerModelsSummary} · {maxSpeakersDraft} speakers · {settings.state.sample_rate} Hz</span>
      {#each [...downloadingModels] as modelId (modelId)}
        <span class="disclosure-hint" role="status">
          Downloading {modelId}{downloadProgress[modelId] ? ` · ${Math.round(downloadProgress[modelId].downloaded / (downloadProgress[modelId].total || 1) * 100)}%` : '…'}
        </span>
      {/each}
    </summary>
  <DiarizationModelsSection
    {pyannoteModels}
    downloadingModels={downloadingModels}
    {downloadProgress}
    onDownload={handleDownloadModel}
    onDownloadPack={handleDownloadModelPack}
    onDelete={handleDeleteModel}
    {formatBytes}
  />

  <div class="form-group">
    <label class="form-label checkbox-label">
      <input
        type="checkbox"
        checked={settings.state.diarize}
        disabled={!diarizationSupported && !settings.state.diarize}
        onchange={(e: Event) => {
          const checked = (e.target as HTMLInputElement).checked;
          void handleDiarizeToggle(checked);
        }}
      />
      <span>Identify speakers (diarization)</span>
    </label>
    {#if diarizationSupported}
      <span class="form-hint">Off by default. Labels speakers automatically (&quot;Speaker 1 / Speaker 2&quot;, or Clinician / Patient if role labeling is enabled below) — attribution is automatic and may be wrong. Uses Community-1 (VBx) when installed, or Legacy Pyannote 3.0.</span>
    {:else if settings.state.diarize}
      <span class="form-hint">Speaker identification is enabled, but no complete diarization model set above is installed. Uncheck to turn off speaker labels, or download the Community-1 pack (recommended) or legacy models above.</span>
    {:else}
      <span class="form-hint">Download the Community-1 pack (recommended) or legacy Pyannote 3.0 models above before speaker labels can be turned on.</span>
    {/if}
  </div>

  {#if settings.state.diarize}
    <div class="diarization-options" data-testid="diarization-options">
      <div class="form-group">
        <label class="form-label checkbox-label">
          <input
            type="checkbox"
            checked={settings.state.diarization_streaming ?? true}
            onchange={(e: Event) => {
              const checked = (e.target as HTMLInputElement).checked;
              void handleDiarizationOptionToggle('diarization_streaming', checked);
            }}
          />
          <span>Live diarization during recording</span>
        </label>
        <span class="form-hint">Runs speaker analysis in the background while recording for near-instant speaker labels after stopping.</span>
      </div>

      <div class="form-group">
        <label class="form-label checkbox-label">
          <input
            type="checkbox"
            checked={settings.state.diarization_llm_refine ?? false}
            onchange={(e: Event) => {
              const checked = (e.target as HTMLInputElement).checked;
              void handleDiarizationOptionToggle('diarization_llm_refine', checked);
            }}
          />
          <span>Refine speaker turn seams with local AI</span>
        </label>
        <span class="form-hint">Uses your configured local AI model to clean up awkward mid-sentence speaker boundaries while strictly preserving verbatim transcript words.</span>
      </div>

      <div class="form-group">
        <label class="form-label checkbox-label">
          <input
            type="checkbox"
            checked={settings.state.diarization_role_labels ?? false}
            onchange={(e: Event) => {
              const checked = (e.target as HTMLInputElement).checked;
              void handleDiarizationOptionToggle('diarization_role_labels', checked);
            }}
          />
          <span>Label speakers as Clinician / Patient (local AI)</span>
        </label>
        <span class="form-hint">Conservatively labels speakers as Clinician and Patient only when local AI has high confidence; otherwise keeps neutral &quot;Speaker 1 / Speaker 2&quot; labels.</span>
      </div>
    </div>
  {/if}

  <div class="form-group">
    <label for="max-speakers" class="form-label">
      Max speakers
      <span class="badge-value">{maxSpeakersDraft}</span>
    </label>
    <input
      id="max-speakers"
      type="range"
      class="range-input"
      min={1}
      max={8}
      value={maxSpeakersDraft}
      disabled={!diarizationSupported}
      oninput={(e: Event) => {
        maxSpeakersDraft = parseInt((e.target as HTMLInputElement).value, 10);
      }}
      onchange={handleMaxSpeakersCommit}
    />
    <span class="form-hint">{#if diarizationSupported}Limits the number of speaker clusters. Set to the expected number of people in the conversation (typically 2–3). Only applies when speaker identification is enabled.{:else}Requires the Community-1 pack or legacy Pyannote 3.0 models above.{/if}</span>
  </div>

  <div class="form-group">
    <label for="sample-rate" class="form-label">Sample Rate</label>
    <select
      id="sample-rate"
      value={settings.state.sample_rate}
      onchange={handleSampleRateChange}
    >
      <option value={16000}>16000 Hz</option>
      <option value={44100}>44100 Hz</option>
      <option value={48000}>48000 Hz</option>
    </select>
  </div>

  </details>

  <div class="form-group">
    <label class="form-label checkbox-label">
      <input
        type="checkbox"
        checked={settings.state.auto_generate_soap}
        onchange={(e: Event) => {
          const checked = (e.target as HTMLInputElement).checked;
          void settings.updateField('auto_generate_soap', checked).catch(() => {});
        }}
      />
      <span>Auto-generate SOAP after recording</span>
    </label>
    <span class="form-hint">When enabled, transcription and SOAP generation start automatically after you stop recording.</span>
  </div>

</section>

<style>
  .settings-disclosure { border-top: 1px solid var(--border); }
  .settings-disclosure > summary {
    min-height: 44px;
    padding: 14px 0;
    font-weight: 600;
    color: var(--text-primary);
    cursor: pointer;
  }
  .settings-disclosure > .form-group,
  .settings-disclosure > .diarization-options { margin-top: 16px; }
  .diarization-options {
    display: flex;
    flex-direction: column;
    gap: 12px;
    padding-left: 14px;
    border-left: 2px solid var(--border);
  }
  .disclosure-hint {
    display: block;
    margin-top: 4px;
    font-weight: 400;
    font-size: 13px;
    color: var(--text-secondary);
    overflow-wrap: anywhere;
  }
  .settings-section :global(.form-hint),
  .settings-section :global(.model-desc),
  .settings-section :global(.model-size) { color: var(--text-secondary); }

  .settings-section {
    display: flex;
    flex-direction: column;
    gap: 16px;
  }

  .section-title {
    font-size: 15px;
    font-weight: 600;
    color: var(--text-primary);
    padding-bottom: 8px;
    border-bottom: 1px solid var(--border-light);
    margin-bottom: 4px;
  }

  .form-group {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }

  .radio-fieldset {
    border: 0;
    padding: 0;
    margin: 0 0 0.75rem 0;
  }
  .radio-fieldset legend {
    padding: 0;
    margin-bottom: 0.25rem;
  }

  .form-label {
    font-size: 13px;
    font-weight: 500;
    color: var(--text-secondary);
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .form-hint {
    font-size: 11px;
    color: var(--text-secondary);
  }

  .badge-value {
    font-size: 11px;
    font-weight: 600;
    color: var(--accent-solid);
    background-color: var(--accent-light);
    border: 1px solid color-mix(in srgb, var(--accent) 30%, transparent);
    border-radius: var(--radius-sm);
    padding: 1px 6px;
    margin-left: 4px;
  }

  .range-input {
    -webkit-appearance: auto;
    appearance: auto;
    border: none;
    background: transparent;
    padding: 0;
    min-height: 0;
    cursor: pointer;
    accent-color: var(--accent);
  }

  .range-input:focus {
    box-shadow: none;
  }

  .checkbox-label {
    cursor: pointer;
    user-select: none;
  }

  .checkbox-label input[type='checkbox'] {
    width: auto;
    cursor: pointer;
  }

  .radio-row {
    display: flex;
    gap: 16px;
    align-items: center;
  }

  .radio-label {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    cursor: pointer;
    user-select: none;
    font-size: 13px;
    color: var(--text-primary);
  }

  .radio-label input[type='radio'] {
    width: auto;
    cursor: pointer;
    margin: 0;
  }

</style>
