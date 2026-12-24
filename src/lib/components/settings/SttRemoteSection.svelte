<script lang="ts">
  import { onDestroy, onMount, untrack } from 'svelte';
  import { settings } from '../../stores/settings.svelte';
  import { testSttRemoteConnection, setApiKey, getApiKey } from '../../api/settings';
  import { reinitProviders } from '../../api/chat';
  import {
    getRemoteSttCapabilities,
    pairedConnection,
    type RemoteSttCapabilities,
    type RemoteSttEngine,
  } from '../../api/sharing';
  import { classifyEndpoint, isLocalOrAllowed } from '../../utils/endpointPolicy';
  import { cohereSupportsLanguage } from '../../types';
  import { remoteStt } from '../../stores/remoteStt.svelte';
  import { formatError } from '../../types/errors';
  import { useTestConnection } from '../../composables/useTestConnection.svelte';
  import Callout from './Callout.svelte';

  const sttOk = $derived(isLocalOrAllowed(settings.state.stt_remote_host ?? '', settings.state.allow_public_endpoint));
  const sttKind = $derived(classifyEndpoint(settings.state.stt_remote_host ?? ''));

  const test = useTestConnection();
  let sttRemoteApiKey = $state('');

  /** Inline port-validation message — an invalid port is never persisted,
   *  so the field is reverted and told why instead of silently lying. */
  let portError = $state('');
  /** Non-fatal provider-reload error after saving a manual host/port/model field. */
  let manualReinitError = $state('');

  /** Opaque credential identity token — never contains the key plaintext.
   *  Advances only when `setApiKey` persists a genuinely different value than
   *  what was already stored (`null` absent vs `string`, exact equality), so a
   *  no-op re-save of the loaded pairing bearer or a failed write never
   *  invalidates the paired observation. */
  let keyIdentity = $state(0);
  /** Last known persisted value of `stt_remote_api_key`: `undefined` before
   *  initial load resolves, `null` when absent, or the exact stored string
   *  (empty string is distinct from `null`, matching backend key storage). */
  let persistedKey: string | null | undefined = undefined;
  /** Tracks a successful `setApiKey` that landed while `persistedKey` was
   *  still `undefined` (unknown baseline). Reconciled if the initial
   *  `getApiKey` resolves later before a post-save capability response
   *  authoritatively observes the new state. Never logged or displayed. */
  let unverifiedSave: { key: string; tokenAtSave: number } | null = null;

  /** Identity of the persisted remote endpoint + credential. Scopes the last
   *  positive ownership observation across transient discovery failures so a
   *  real host/port/credential change invalidates it immediately. */
  const endpointIdentity = $derived(
    `${(settings.committedState ?? settings.state).stt_remote_host ?? ''}\0${(settings.committedState ?? settings.state).stt_remote_port ?? 0}\0${keyIdentity}`,
  );
  const initialIdentity = untrack(() => endpointIdentity);

  type OwnershipObservation =
    | { kind: 'paired'; identity: string; document: RemoteSttCapabilities }
    | { kind: 'custom'; identity: string };

  /** Last positively observed ownership, scoped to the endpoint/key identity
   *  it was observed on. Cleared/replaced on every successful fetch, but kept
   *  across transient discovery failures (`capabilities === null`) so an
   *  unreachable server is never mistaken for confirmed custom ownership. */
  let lastObservation = $state<OwnershipObservation | null>(null);

  /** The paired office server's engines. `null` until a fetch answers, and
   *  after a failed one — then the manual controls stay in charge. */
  let capabilities = $state<RemoteSttCapabilities | null>(null);
  let serverLabel = $state('');
  let loading = $state(false);
  /** True once any fetch has answered. Only the FIRST fetch may withhold
   *  the manual fields behind the "Checking…" row; later refetches run
   *  behind whatever view is already on screen, so it never blinks. */
  let answered = $state(false);
  let capabilitiesError = $state('');
  /** Why a refused engine change. */
  let engineError = $state('');
  /** Generation token: only the newest fetch may write UI state, so a
   *  Refresh, an address edit, or an unmount never leaves a stale view. */
  let fetchToken = 0;
  let disposed = false;

  /** True only while the remote STT endpoint is the paired server's own. */
  const usesPairedServer = $derived(capabilities?.uses_paired_server === true);
  const engines = $derived<RemoteSttEngine[]>(capabilities?.engines ?? []);
  /** The engine choice on show: the user's latest action — saved, or still
   *  being saved. */
  const chosenEngine = $derived(settings.state.stt_remote_engine ?? null);
  /** The saved engine choice as PERSISTED — what a provider rebuild reads.
   *  The optimistic value can be a choice whose save is about to fail. */
  const savedEngine = $derived(
    (settings.committedState ?? settings.state).stt_remote_engine ?? null,
  );
  const cohereAllowed = $derived(cohereSupportsLanguage(settings.state.language));
  const activeLabel = $derived(
    engines.find((engine) => engine.id === capabilities?.active_engine)?.label ?? 'its default',
  );

  /** Why this server cannot be asked for `engine`; empty when it can. */
  function unavailableReason(engine: RemoteSttEngine): string {
    if (!engine.available) return 'Not set up on the office server';
    if (engine.id === 'cohere' && !cohereAllowed) {
      return 'Choose a supported explicit transcription language to use it (Auto-detect and Hindi are not available)';
    }
    return '';
  }

  const savedChoice = $derived(savedEngine ? engines.find((engine) => engine.id === savedEngine) ?? null : null);
  /** The engine the server runs itself — what "Server default" means here. */
  const serverDefault = $derived(
    usesPairedServer ? engines.find((engine) => engine.id === capabilities?.active_engine) ?? null : null,
  );
  /** Resolve an engine preference (`null` = "Server default") against the
   *  paired office server. Returns `null` whenever transcription does not
   *  use the paired server, so paired preferences never bleed onto a custom
   *  endpoint. */
  function resolvePairedEngine(
    choice: 'whisper' | 'cohere' | null,
  ): RemoteSttEngine | null {
    if (!usesPairedServer) return null;
    const explicit = choice ? engines.find((engine) => engine.id === choice) ?? null : null;
    return explicit ?? serverDefault;
  }

  /** The engine this room's recordings really use: the saved choice, else
   *  the paired server's own. Nothing is assumed about a custom server. */
  const effectiveEngine = $derived<RemoteSttEngine | null>(resolvePairedEngine(savedEngine));
  const savedChoiceUnavailable = $derived(savedChoice !== null && !savedChoice.available);
  const effectiveCohereRefused = $derived(effectiveEngine?.id === 'cohere' && !cohereAllowed);

  /** The freshest positive ownership observation that still applies to the
   *  CURRENT endpoint/key identity. Preserved across transient discovery
   *  failures (`capabilities === null`), and invalidated immediately whenever
   *  Host, Port, or the saved API key actually changes. */
  const scopedObservation = $derived<OwnershipObservation | null>(
    lastObservation?.identity === endpointIdentity ? lastObservation : null,
  );

  /** Resolve an engine choice (`null` = "Server default") against a paired
   *  server's capabilities. When `choice` is `null` and the server's active
   *  engine is not positively known to be Whisper, stay conservative
   *  (`'cohere'`) rather than permitting languages Cohere refuses. */
  function resolvePairedChoiceId(
    choice: 'whisper' | 'cohere' | null,
    doc: RemoteSttCapabilities,
  ): 'whisper' | 'cohere' {
    if (choice === 'cohere') return 'cohere';
    if (choice === 'whisper' && doc.engines.some((engine) => engine.id === 'whisper')) {
      return 'whisper';
    }
    return doc.active_engine === 'whisper' ? 'whisper' : 'cohere';
  }

  /** Committed engine for the language guard: follows the live paired server,
   *  or its last positive observation on this exact unchanged endpoint/key
   *  across a failed refresh. Empty once confirmed custom or after a real
   *  endpoint/key change. */
  const committedGuardEngine = $derived<'' | 'whisper' | 'cohere'>(
    scopedObservation?.kind === 'paired'
      ? resolvePairedChoiceId(savedEngine, scopedObservation.document)
      : '',
  );

  /** Pending engine for the language guard: resolves the pending selection
   *  (including `null`/Server default) under the same endpoint/key identity.
   *  Stays conservative on unknown discovery when ownership has neither been
   *  confirmed custom nor invalidated by an endpoint/key change; releases
   *  immediately on confirmed custom, a real host/port/key change, or a
   *  failed pending save. */
  const pendingGuardEngine = $derived<'' | 'whisper' | 'cohere'>(
    !settings.isPending('stt_remote_engine')
      ? ''
      : scopedObservation?.kind === 'paired'
        ? resolvePairedChoiceId(chosenEngine, scopedObservation.document)
        : scopedObservation === null && lastObservation === null && endpointIdentity === initialIdentity
          ? (chosenEngine === 'whisper' ? 'whisper' : 'cohere')
          : '',
  );

  /** The engine the language rule applies to. A paired Cohere choice —
   *  explicit, or "Server default" on a Cohere (or unknown-engine) office
   *  server — counts from the moment it is made: its save is about to land,
   *  and a language Cohere refuses picked meanwhile would be persisted with
   *  it. A move AWAY from Cohere counts only once it has saved: until then
   *  Cohere is still what transcribes if that save fails, so freeing Hindi
   *  early could leave it paired with a language it refuses. */
  const languageEngine = $derived<'' | 'whisper' | 'cohere'>(
    pendingGuardEngine === 'cohere' ? 'cohere' : committedGuardEngine,
  );

  // The rest of the Audio pane (the language picker) keys on the engine that
  // will really transcribe, not only on an explicit choice.
  $effect(() => {
    remoteStt.effectiveEngine = languageEngine;
    return () => {
      remoteStt.effectiveEngine = '';
    };
  });

  /** ONE capability fetch + synchronous publication, owning the token from
   *  here on. Every writer — mount, a save landing, Refresh, Test Connection —
   *  goes through here so final freshness/identity validation and state
   *  publication execute in ONE synchronous turn after the last `await`, with
   *  zero inter-continuation gap.
   *
   *  Returns the published document, or `null` when superseded/discarded (or
   *  handled as a load error). In `'probe'` mode, the newest fetch's error is
   *  rethrown for `useTestConnection` to report while leaving the view alone. */
  async function fetchAndPublishCapabilities(
    mode: 'load' | 'probe',
  ): Promise<RemoteSttCapabilities | null> {
    const token = ++fetchToken;
    const identity = endpointIdentity;
    loading = true;
    capabilitiesError = '';
    try {
      const result = await getRemoteSttCapabilities();
      // The server's name is cosmetic: failing to read it must not fail discovery.
      const connection = result.uses_paired_server
        ? await pairedConnection().catch(() => null)
        : null;
      // Final freshness/identity check and publication execute synchronously
      // after the last await — no inter-continuation gap can separate them.
      if (disposed || token !== fetchToken) return null;
      if (identity !== endpointIdentity) {
        // Endpoint or credential epoch moved while this fetch was in flight:
        // discard the stale observation and schedule a fresh load under the
        // current identity if no newer fetch has superseded this one.
        queueMicrotask(() => {
          if (!disposed && token === fetchToken) void loadCapabilities();
        });
        return null;
      }
      capabilities = result;
      serverLabel = connection?.label ?? '';
      lastObservation = result.uses_paired_server
        ? { kind: 'paired', identity, document: result }
        : { kind: 'custom', identity };
      if (unverifiedSave !== null && token > unverifiedSave.tokenAtSave) {
        unverifiedSave = null;
      }
      if (mode === 'load') retireProbeStatus();
      return result;
    } catch (err) {
      if (disposed || token !== fetchToken) return null;
      if (mode === 'load') {
        capabilities = null;
        serverLabel = '';
        capabilitiesError = formatError(err) || 'Could not read the office server.';
        retireProbeStatus();
        return null;
      }
      throw err;
    } finally {
      if (!disposed && token === fetchToken) {
        loading = false;
        answered = true;
      }
    }
  }

  /** True while the connection status on show belongs to the paired test —
   *  a claim about ONE observation of the office server. */
  let statusFromProbe = false;

  /** A newer observation of the office server has landed, whatever it
   *  found: a connection result about an earlier one describes something the
   *  user is no longer looking at, and goes. */
  function retireProbeStatus(): void {
    if (!statusFromProbe) return;
    statusFromProbe = false;
    test.reset();
  }

  /** Re-read the paired server's engines and put the answer on screen —
   *  unless a newer fetch has taken over while this one was in flight. */
  async function loadCapabilities(): Promise<void> {
    await fetchAndPublishCapabilities('load');
  }

  /** After the API key has been SAVED: re-read ownership. A typed-in key is
   *  not a settings save, so the effect below never sees it land. */
  async function reloadAfterSave(): Promise<void> {
    await loadCapabilities();
  }

  /** Pairing-aware connection test: the backend resolves the pairing's own
   *  endpoint and bearer, exactly as discovery does. The manual API key is
   *  optional — it may be absent, or still loading — so the paired test
   *  must never depend on it.
   *
   *  It is a capability writer like any other and sits inside the same
   *  fence: its answer is put on screen only if nothing newer started while
   *  it was in flight, and it supersedes anything older. Returning `null`
   *  tells `useTestConnection` this run was superseded so it never publishes
   *  a stale status or disturbs a newer run's status. */
  async function probePairedServer(): Promise<string | null> {
    // An error — only ever the NEWEST fetch's — is reported as itself, and
    // leaves the view alone: a failed probe is not evidence of a different
    // server.
    const document = await fetchAndPublishCapabilities('probe');
    if (!document) return null;
    if (!document.uses_paired_server) {
      throw new Error('The paired office server is no longer used for transcription.');
    }
    const offered = document.engines
      .filter((engine) => engine.available)
      .map((engine) => engine.label);
    return `Connected \u{2014} ${offered.join(', ') || 'no engines'} available`;
  }

  // Fetch on mount, and again whenever the server address changes or a
  // settings save lands: editing Host, Port or the transcription mode can
  // turn the paired server into a custom one, or back. The store updates its
  // state optimistically — before the backend can see the change — so the
  // fetch that runs on `pendingSaves` returning to zero is the one that
  // reflects what was actually saved.
  $effect(() => {
    void settings.state.stt_remote_host;
    void settings.state.stt_remote_port;
    void settings.pendingSaves;
    untrack(() => {
      void loadCapabilities();
    });
  });

  onMount(() => {
    getApiKey('stt_remote_api_key').then((key) => {
      if (disposed) return;
      if (persistedKey === undefined) {
        persistedKey = key;
        if (key && !sttRemoteApiKey) sttRemoteApiKey = key;
        return;
      }
      // A save landed before this initial read resolved. Never overwrite the
      // saved value or editor; reconcile whether that save actually changed
      // the stored credential if no post-save capability response has already
      // authoritatively answered.
      if (unverifiedSave !== null) {
        const changed = unverifiedSave.key !== key;
        unverifiedSave = null;
        if (changed) keyIdentity += 1;
      }
    }).catch(() => { /* ignore — keychain miss leaves baseline unknown */ });
  });

  onDestroy(() => {
    disposed = true;
  });

  async function handleEngineChange(e: Event) {
    const select = e.target as HTMLSelectElement;
    const picked = engines.find((candidate) => candidate.id === select.value) ?? null;
    // "Server default" means whatever engine the server runs itself.
    const engine = picked ?? serverDefault;
    engineError = '';
    // The handler is the guard, not the option's disabled attribute.
    const reason = engine ? unavailableReason(engine) : '';
    if (reason) {
      engineError = engine?.id === 'cohere' && engine.available
        ? 'Choose a supported explicit transcription language before selecting Cohere. Auto-detect and Hindi are unavailable.'
        : `${engine?.label ?? 'That engine'} is not set up on the office server.`;
      select.value = chosenEngine ?? '';
      return;
    }
    try {
      // The PICKED value is what is saved: "Server default" stays unset even
      // though it resolves to the server's own engine.
      await settings.updateField('stt_remote_engine', picked?.id ?? null);
    } catch {
      select.value = chosenEngine ?? '';
      return;
    }
    // The provider is built with the engine choice, so rebuild it.
    try {
      await reinitProviders();
    } catch (err) {
      engineError = `Could not apply the engine: ${formatError(err)}`;
    }
  }
</script>

{#snippet manualFields()}
  <div class="form-group">
    <label for="stt-remote-host" class="form-label">Host</label>
    <input
      id="stt-remote-host"
      type="text"
      placeholder="computer-a.tailnet.ts.net"
      value={settings.state.stt_remote_host ?? ''}
      onchange={async (e) => {
        const input = e.target as HTMLInputElement;
        manualReinitError = '';
        try {
          await settings.updateField('stt_remote_host', input.value);
        } catch {
          input.value = settings.state.stt_remote_host ?? '';
          return;
        }
        statusFromProbe = false;
        test.reset();
        try {
          await reinitProviders();
        } catch (err) {
          manualReinitError = `Saved, but could not reload transcription provider: ${formatError(err)}`;
        }
      }}
      class="text-input"
    />
    {#if !sttOk}
      <Callout kind="warning">
        ⚠ This is a public-internet address ({sttKind}). PHI may leave your device.
        Enable <em>Allow public endpoints</em> in Advanced settings to use this anyway.
      </Callout>
    {/if}
  </div>
  <div class="form-group">
    <label for="stt-remote-port" class="form-label">Port</label>
    <input
      id="stt-remote-port"
      type="number"
      value={settings.state.stt_remote_port ?? 8080}
      min="1"
      max="65535"
      onchange={async (e) => {
        const input = e.target as HTMLInputElement;
        const value = parseInt(input.value, 10);
        if (value >= 1 && value <= 65535) {
          portError = '';
          manualReinitError = '';
          try {
            await settings.updateField('stt_remote_port', value);
          } catch {
            input.value = String(settings.state.stt_remote_port ?? 8080);
            return;
          }
          statusFromProbe = false;
          test.reset();
          try {
            await reinitProviders();
          } catch (err) {
            manualReinitError = `Saved, but could not reload transcription provider: ${formatError(err)}`;
          }
        } else {
          portError = 'Port must be between 1 and 65535.';
          input.value = String(settings.state.stt_remote_port ?? 8080);
        }
      }}
      class="text-input port-input"
      aria-invalid={portError ? 'true' : undefined}
    />
    {#if portError}
      <span class="field-error" role="alert">{portError}</span>
    {/if}
  </div>
  <div class="form-group">
    <label for="stt-remote-model" class="form-label">Model</label>
    <input
      id="stt-remote-model"
      type="text"
      value={settings.state.stt_remote_model ?? ''}
      onchange={async (e) => {
        const input = e.target as HTMLInputElement;
        manualReinitError = '';
        try {
          await settings.updateField('stt_remote_model', input.value);
        } catch {
          input.value = settings.state.stt_remote_model ?? '';
          return;
        }
        try {
          await reinitProviders();
        } catch (err) {
          manualReinitError = `Saved, but could not reload transcription provider: ${formatError(err)}`;
        }
      }}
      class="text-input"
    />
    <span class="form-hint">Model name as served by your Whisper server (e.g. <code>whisper-1</code>).</span>
    {#if manualReinitError}
      <span class="field-error" role="alert">{manualReinitError}</span>
    {/if}
  </div>
  <div class="form-group">
    <label for="stt-remote-key" class="form-label">API key (optional)</label>
    <input
      id="stt-remote-key"
      type="password"
      bind:value={sttRemoteApiKey}
      class="text-input"
    />
    <button
      class="btn-test-connection"
      type="button"
      onclick={() =>
        test.run(async () => {
          statusFromProbe = false;
          const savedKey = sttRemoteApiKey;
          await setApiKey('stt_remote_api_key', savedKey);
          if (persistedKey === undefined) {
            // Baseline unknown (initial read still pending or failed): do NOT
            // treat unknown as proof of inequality. Record the save for
            // reconciliation when the baseline or post-save discovery resolves.
            persistedKey = savedKey;
            unverifiedSave = { key: savedKey, tokenAtSave: fetchToken };
          } else if (savedKey !== persistedKey) {
            persistedKey = savedKey;
            unverifiedSave = null;
            keyIdentity += 1;
          }
          // The key IS saved: whether remote STT is still the paired
          // server's no longer depends on anything that happens below.
          const refreshed = reloadAfterSave();
          let rebuildError = '';
          try {
            await reinitProviders();
          } catch (err) {
            rebuildError = formatError(err);
          }
          await refreshed;
          if (rebuildError) {
            throw new Error(
              `Key saved, but the transcription server could not be applied: ${rebuildError}. Restart FerriScribe to apply it.`,
            );
          }
          return 'Key saved.';
        })}
    >Save key</button>
    <span class="form-hint">Leave blank and click Save to clear.</span>
  </div>
{/snippet}

{#if usesPairedServer}
  <div class="form-group">
    <span class="form-label">Office server</span>
    <span class="server-status" role="status">
      {serverLabel ? `${serverLabel} · ` : ''}Connected{loading ? ' · checking…' : ''}
    </span>
    <span class="form-hint">Engines are read from the office server with your pairing — no address or key needed.</span>
  </div>

  {#if capabilities?.legacy_server}
    <Callout kind="info" role="status">
      This office server runs an older version of FerriScribe, so it offers a single
      transcription engine. Update it to choose between engines.
    </Callout>
  {/if}

  <div class="form-group">
    <label for="stt-remote-engine" class="form-label">Transcription engine</label>
    <select id="stt-remote-engine" value={chosenEngine ?? ''} onchange={handleEngineChange}>
      <option value="">Server default ({activeLabel})</option>
      {#each engines as engine (engine.id)}
        <option value={engine.id} disabled={unavailableReason(engine) !== ''}>{engine.label}</option>
      {/each}
    </select>
    {#each engines.filter((candidate) => unavailableReason(candidate) !== '') as engine (engine.id)}
      <span class="form-hint">{engine.label}: {unavailableReason(engine)}</span>
    {/each}
    <span class="form-hint">Each room picks its own engine; this never changes the office machine's setting.</span>
    <span class="form-hint">Engines are read when Office Sharing starts on the office machine. To offer a newly installed engine, restart Office Sharing there.</span>
    {#if savedChoiceUnavailable}
      <Callout kind="warning">
        The office server no longer offers {savedChoice?.label}. Choose another engine.
      </Callout>
    {:else if effectiveCohereRefused}
      <Callout kind="warning">
        {#if savedEngine}
          {effectiveEngine?.label} cannot transcribe the current language. Choose a supported
          explicit transcription language or switch engines.
        {:else}
          The office server's default engine ({effectiveEngine?.label}) cannot transcribe the current language. Choose a supported explicit transcription language, or pick Whisper if the server offers it.
        {/if}
      </Callout>
    {/if}
    {#if engineError}
      <Callout kind="warning">{engineError}</Callout>
    {/if}
  </div>

  <div class="form-group actions">
    <button
      class="btn-test-connection"
      type="button"
      onclick={() => void loadCapabilities()}
    >Refresh</button>
    <button
      class="btn-test-connection"
      type="button"
      disabled={test.status === 'testing'}
      onclick={() =>
        test.run(async () => {
          statusFromProbe = true;
          return probePairedServer();
        })}
    >{test.status === 'testing' ? 'Testing…' : 'Test Connection'}</button>
    {#if test.status === 'success'}
      <span class="test-result test-success">✓ {test.message}</span>
    {:else if test.status === 'error'}
      <span class="test-result test-error">✗ {test.message}</span>
    {/if}
  </div>

  <details class="settings-disclosure">
    <summary>
      <span>Manual server configuration</span>
      <span class="disclosure-hint">Host, port, model &amp; API key</span>
    </summary>
    {@render manualFields()}
  </details>
{:else if !answered}
  <div class="form-group actions">
    <span class="form-hint" role="status">Checking your office server…</span>
    <button
      class="btn-test-connection"
      type="button"
      onclick={() => void loadCapabilities()}
    >Refresh</button>
  </div>
{:else}
  {#if capabilitiesError}
    <Callout kind="danger">
      Could not read the office server's engines: {capabilitiesError}
      Enter the server manually below, or try again.
    </Callout>
    <div class="form-group">
      <button
        class="btn-test-connection"
        type="button"
        onclick={() => void loadCapabilities()}
      >Refresh</button>
    </div>
  {/if}
  {@render manualFields()}
  <div class="form-group">
    <button
      class="btn-test-connection"
      type="button"
      disabled={test.status === 'testing'}
      onclick={() =>
        test.run(async () => {
          statusFromProbe = false;
          return testSttRemoteConnection(
            settings.state.stt_remote_host || 'localhost',
            settings.state.stt_remote_port || 8080,
            sttRemoteApiKey || null,
          );
        })}
    >{test.status === 'testing' ? 'Testing…' : 'Test Connection'}</button>
    {#if test.status === 'success'}
      <span class="test-result test-success">✓ {test.message}</span>
    {:else if test.status === 'error'}
      <span class="test-result test-error">✗ {test.message}</span>
    {/if}
  </div>
{/if}

<style>
  .form-group {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }

  .form-group.actions {
    flex-direction: row;
    align-items: center;
    flex-wrap: wrap;
    gap: 10px;
  }

  .form-label {
    font-size: 13px;
    font-weight: 500;
    color: var(--text-secondary);
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .server-status {
    font-size: 13px;
    color: var(--text-primary);
  }

  .form-hint {
    font-size: 11px;
    color: var(--text-secondary);
  }

  .form-hint code {
    font-size: 10px;
    background-color: var(--bg-tertiary, #374151);
    padding: 1px 4px;
    border-radius: 3px;
  }

  .settings-disclosure {
    border-top: 1px solid var(--border);
  }

  .settings-disclosure > summary {
    min-height: 44px;
    padding: 14px 0;
    font-weight: 600;
    color: var(--text-primary);
    cursor: pointer;
  }

  .settings-disclosure > .form-group {
    margin-top: 16px;
  }

  .disclosure-hint {
    display: block;
    margin-top: 4px;
    font-weight: 400;
    font-size: 13px;
    color: var(--text-secondary);
  }

  .port-input {
    max-width: 120px;
  }

  .field-error {
    font-size: 11px;
    color: var(--danger-text);
  }

  .btn-test-connection {
    align-self: flex-start;
    padding: 6px 14px;
    font-size: 13px;
    font-weight: 500;
    color: var(--text-secondary);
    background-color: var(--bg-tertiary, #374151);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    cursor: pointer;
    transition: background-color 0.15s ease, color 0.15s ease, border-color 0.15s ease;
  }

  .btn-test-connection:hover:not(:disabled) {
    background-color: var(--bg-hover);
    color: var(--text-primary);
    border-color: var(--accent);
  }

  .btn-test-connection:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }

  .test-result {
    font-size: 13px;
  }

  .test-success {
    color: var(--success-text);
  }

  .test-error {
    color: var(--danger-text);
  }

  .text-input {
    padding: 8px 10px;
    font-size: 13px;
    background-color: var(--bg-input);
    color: var(--text-primary);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
  }
</style>
