<script lang="ts">
  import { onMount } from 'svelte';
  import { open } from '@tauri-apps/plugin-dialog';
  import { revealItemInDir } from '@tauri-apps/plugin-opener';
  import { settings } from '../../stores/settings.svelte';
  import {
    backupConfigureFolder,
    configureBackupAgent,
    describeWhen,
    getBackupStatus,
    escrowInit,
    escrowVerify,
    installBackupSchedule,
    onBackupJobEvent,
    parseTimeOfDay,
    runBackupNow,
    testBackupAgent,
    testBackupDestination,
    type AgentProbe,
    type BackupJobEvent,
    type BackupJobResult,
    type DestinationProbe,
  } from '../../api/backup';

  interface Props {
    /** Tighter chrome when rendered inside onboarding. */
    embedded?: boolean;
    /** Disable the Done button while an outer host (e.g. onboarding) is finishing. */
    doneDisabled?: boolean;
    /** Called when the user finishes the flow. */
    onDone?: () => void;
  }
  const { embedded = false, doneDisabled = false, onDone }: Props = $props();

  type Step = 'destination' | 'escrow' | 'schedule' | 'firstrun';
  const STEPS: { id: Step; label: string }[] = [
    { id: 'destination', label: 'Where backups live' },
    { id: 'escrow', label: 'Recovery key' },
    { id: 'schedule', label: 'When' },
    { id: 'firstrun', label: 'First backup' },
  ];

  let step = $state<Step>('destination');
  let kind = $state<'folder' | 'agent' | null>(null);
  let folderPath = $state('');
  let probe = $state<DestinationProbe | null>(null);
  let probing = $state(false);
  let agentUrl = $state('');
  let agentToken = $state('');
  let agentTesting = $state(false);
  let agentProbe = $state<AgentProbe | null>(null);
  // Stage07 B2b2: manual NONSECRET admin trust-export import, saved
  // explicitly — independent of installing a schedule.
  let trustExport = $state('');
  let savingConfig = $state(false);
  let saveError = $state<string | null>(null);
  let savedConfig = $state<{ targetId: string; scope: string; url: string } | null>(null);
  let folderSaveBusy = $state(false);
  let folderSaveError = $state<string | null>(null);
  let persistedFolderPath = $state<string | null>(null);
  let folderProbeSeq = 0;
  let agentProbeSeq = 0;

  let escrowDir = $state('');
  let escrowBusy = $state(false);
  let escrowResult = $state<{ sheetPath: string; usbPath: string } | null>(null);
  let escrowVerified = $state(false);
  let escrowError = $state<string | null>(null);
  let sheetConfirmed = $state(false);

  let time = $state('03:30');
  let scheduleBusy = $state(false);
  let scheduleError = $state<string | null>(null);
  let scheduleInstalled = $state(false);

  let jobLines = $state<BackupJobEvent[]>([]);
  let jobRunning = $state(false);
  // Stage07 B2b2: the structured run outcome — queued/verified/failed/
  // skipped are DIFFERENT truths, never one boolean.
  let jobResult = $state<BackupJobResult | null>(null);
  let jobError = $state<string | null>(null);

  // Stage09 P4: SAME-screen read-only `Refresh backup status` after a
  // status-write failure — fenced against stale replies (monotonic
  // sequence) and unmount. It shows the latest authoritative SAVED
  // facts or an honest read error; it can NEVER clear the original
  // status-write-failed warning, manufacture a repaired persistence or
  // flip statusWriteFailed — only a NEW actual backup_run_now result
  // without a status-write failure replaces the uncertain attempt
  // (runFirstBackup overwrites jobResult wholesale).
  let statusRefresh = $state<{ detail: string; fresh: boolean } | null>(null);
  let refreshSeq = 0;
  let statusRefreshing = $state(false);
  let refreshError = $state<string | null>(null);
  let wizardDisposed = false;

  onMount(() => {
    return () => {
      // Cleanup after unmount: a delayed reply resolves into a disposed
      // component and is dropped, not rendered.
      wizardDisposed = true;
    };
  });

  async function refreshBackupStatus() {
    const seq = ++refreshSeq;
    statusRefreshing = true;
    refreshError = null;
    try {
      const s = await getBackupStatus();
      if (wizardDisposed || seq !== refreshSeq) return; // stale/unmounted reply
      const vp = s.verifiedRecoveryPoint;
      statusRefresh = {
        detail: vp
          ? `verified point ${vp.snapshotId} (${vp.scope.toLowerCase()} scope, ${describeWhen(vp.verifiedAt)})`
          : 'no verified recovery point in the saved status',
        fresh: vp ? s.retentionQualified === true : false,
      };
    } catch (e) {
      if (wizardDisposed || seq !== refreshSeq) return;
      statusRefresh = null;
      refreshError = e instanceof Error ? e.message : String(e);
    } finally {
      if (!wizardDisposed && seq === refreshSeq) statusRefreshing = false;
    }
  }

  // Reflected current configuration (Settings pane / onboarding both
  // start the wizard fresh, but existing users shouldn't have to re-enter
  // a token the app deliberately never shows again).
  // Default `schedSupported = false` so a failed status read on Windows/Linux
  // never locks the user onto the macOS-only schedule step.
  // Default `skipEscrow = false` so clinicians must explicitly confirm they
  // still have their printed recovery sheet rather than blindly skipping escrow.
  let schedSupported = $state(false);
  let alreadyEscrowed = $state(false);
  let skipEscrow = $state(false);
  let hasStoredToken = $state(false);
  let storedAgentUrl = $state('');
  let storedQualificationConfigured = $state(false);

  function normalizeUrl(u: string): string {
    return u.trim().replace(/\/+$/, '').toLowerCase();
  }

  onMount(() => {
    void (async () => {
      if (!settings.loaded) await settings.load();
      if (wizardDisposed) return;
      try {
        const status = await getBackupStatus();
        if (wizardDisposed) return;
        schedSupported = status.scheduleSupported;
        alreadyEscrowed = status.wrappingKeyPresent;
        hasStoredToken = status.hasAppendToken;
        storedQualificationConfigured = status.sourceQualificationConfigured;
        const cfgUrl = (settings.state.backup_target_url ?? '').trim();
        if (status.destinationKind === 'agent' && cfgUrl) {
          storedAgentUrl = cfgUrl;
        }
        // Only seed kind/agentUrl when the user has not already interacted.
        if (kind === null && status.destinationKind === 'agent') {
          kind = 'agent';
          agentUrl = cfgUrl;
        }
      } catch {
        // Status fetch failing must not block the wizard — the probes at
        // each step surface real problems.
      }
    })();
  });

  const stepIndex = $derived(STEPS.findIndex((s) => s.id === step));

  async function pickFolder(defaultPath?: string): Promise<string | null> {
    const selected = await open({ directory: true, defaultPath });
    return typeof selected === 'string' ? selected : null;
  }

  async function chooseFolderDest() {
    const seq = ++folderProbeSeq;
    probe = null;
    folderSaveError = null;
    persistedFolderPath = null;
    const p = await pickFolder();
    if (wizardDisposed || seq !== folderProbeSeq) return;
    if (!p) return;
    folderPath = p;
    kind = 'folder';
    probing = true;
    try {
      const res = await testBackupDestination(folderPath);
      if (wizardDisposed || seq !== folderProbeSeq) return;
      probe = res;
    } catch (e) {
      if (wizardDisposed || seq !== folderProbeSeq) return;
      probe = {
        writable: false,
        freeBytes: null,
        problem: e instanceof Error ? e.message : String(e),
      };
    } finally {
      if (!wizardDisposed && seq === folderProbeSeq) probing = false;
    }
  }

  function invalidateAgentEdit() {
    agentProbeSeq++;
    agentTesting = false;
    agentProbe = null;
    saveError = null;
    savedConfig = null;
  }

  async function testAgent() {
    const seq = ++agentProbeSeq;
    agentProbe = null;
    agentTesting = true;
    try {
      // The optional trust export travels with the probe so the target
      // is checked against the IMPORTED expectations, not self-attested.
      const res = await testBackupAgent(
        agentUrl,
        agentToken,
        trustExport.trim() ? trustExport.trim() : null,
      );
      if (wizardDisposed || seq !== agentProbeSeq) return;
      agentProbe = res;
    } catch (e) {
      if (wizardDisposed || seq !== agentProbeSeq) return;
      agentProbe = { ok: false, problem: e instanceof Error ? e.message : String(e) };
    } finally {
      if (!wizardDisposed && seq === agentProbeSeq) agentTesting = false;
    }
  }

  // Stage07 B2b2: persist destination + expectations WITHOUT installing
  // any schedule — one backend transaction; blank token keeps the stored
  // credential for the SAME target.
  async function saveTargetConfig() {
    saveError = null;
    savedConfig = null;
    savingConfig = true;
    const urlToSave = agentUrl.trim();
    try {
      const r = await configureBackupAgent(
        urlToSave,
        agentToken.trim() ? agentToken.trim() : null,
        trustExport.trim(),
      );
      if (wizardDisposed) return;
      savedConfig = { targetId: r.targetId, scope: r.scope, url: urlToSave };
      storedAgentUrl = urlToSave;
      storedQualificationConfigured = true;
      hasStoredToken = true;
      agentToken = '';
      // Refresh committed settings so subsequent save_settings calls never
      // overwrite backend-persisted backup target/qualification fields.
      await settings.load();
    } catch (e) {
      if (!wizardDisposed) {
        saveError = e instanceof Error ? e.message : String(e);
      }
    } finally {
      if (!wizardDisposed) savingConfig = false;
    }
  }

  const agentMatchesStored = $derived(
    storedAgentUrl.length > 0 && normalizeUrl(agentUrl) === normalizeUrl(storedAgentUrl),
  );
  const agentHasUnsavedEdits = $derived(
    agentToken.trim().length > 0 || trustExport.trim().length > 0,
  );
  const agentSavedForCurrentUrl = $derived(
    savedConfig !== null &&
      normalizeUrl(agentUrl) === normalizeUrl(savedConfig.url) &&
      agentToken.trim().length === 0,
  );
  const agentAlreadyConfigured = $derived(
    agentMatchesStored &&
      hasStoredToken &&
      storedQualificationConfigured &&
      !agentHasUnsavedEdits,
  );

  const destOk = $derived.by(() => {
    if (kind === 'folder') return probe?.writable === true;
    // P1 #19: an agent destination may only advance once `configureBackupAgent`
    // has actually persisted the current URL + trust expectations (or an
    // already-configured qualified target matches the current URL with no
    // unsaved edits). Never advance on raw unsaved inputs.
    if (kind === 'agent') {
      if (agentUrl.trim().length === 0) return false;
      return agentSavedForCurrentUrl || agentAlreadyConfigured;
    }
    return false;
  });

  async function chooseEscrowDir() {
    const p = await pickFolder();
    if (p) escrowDir = p;
  }

  async function runEscrow() {
    escrowError = null;
    escrowBusy = true;
    escrowVerified = false;
    escrowResult = null;
    sheetConfirmed = false;
    try {
      const res = await escrowInit(escrowDir.trim());
      // Verification of recovery material is not optional — run it for
      // both artifacts immediately before exposing verified paths.
      await escrowVerify(res.sheetPath);
      await escrowVerify(res.usbPath);
      if (wizardDisposed) return;
      escrowResult = res;
      escrowVerified = true;
    } catch (e) {
      if (!wizardDisposed) {
        escrowResult = null;
        escrowVerified = false;
        escrowError = e instanceof Error ? e.message : String(e);
      }
    } finally {
      if (!wizardDisposed) escrowBusy = false;
    }
  }

  async function installSchedule() {
    scheduleError = null;
    const parsed = parseTimeOfDay(time);
    if (!parsed) {
      scheduleError = 'Pick a valid time (HH:MM).';
      return;
    }
    const [h, m] = parsed;
    scheduleBusy = true;
    try {
      const trimmedUrl = agentUrl.trim();
      await installBackupSchedule(
        h,
        m,
        kind === 'agent' ? trimmedUrl : null,
        // Blank token means "keep the stored one" — an empty string
        // would be treated by merge_destination as an explicit override
        // and wipe the stored secret.
        kind === 'agent' && agentToken.trim() ? agentToken.trim() : null,
        kind === 'folder' ? folderPath : null,
      );
      if (wizardDisposed) return;
      agentToken = '';
      if (kind === 'agent') {
        hasStoredToken = true;
        storedAgentUrl = trimmedUrl;
      } else if (kind === 'folder') {
        savedConfig = null;
        hasStoredToken = false;
        storedAgentUrl = '';
        storedQualificationConfigured = false;
      }
      scheduleInstalled = true;
      // Refresh committed settings so subsequent save_settings calls never
      // overwrite backend-persisted backup destination/schedule fields.
      await settings.load();
    } catch (e) {
      if (!wizardDisposed) {
        scheduleError = e instanceof Error ? e.message : String(e);
      }
    } finally {
      if (!wizardDisposed) scheduleBusy = false;
    }
  }

  async function runFirstBackup() {
    jobLines = [];
    jobRunning = true;
    jobResult = null;
    jobError = null;
    // Stage09 P4: a NEW actual run supersedes the previous refresh
    // display — the status-write-failed warning itself is carried by
    // the NEW jobResult, never silently repaired by a refresh. A
    // refresh still in flight from BEFORE this run is fenced out
    // (its reply predates the new attempt and is dropped).
    refreshSeq++;
    statusRefresh = null;
    refreshError = null;
    let unlisten: (() => void) | null = null;
    try {
      try {
        unlisten = await onBackupJobEvent((e) => {
          if (!wizardDisposed) jobLines.push(e);
        });
      } catch {
        // Event subscription failure is non-fatal: run the backup anyway.
      }
      const res = await runBackupNow();
      if (!wizardDisposed) jobResult = res;
    } catch (e) {
      // A rejected command is a FAILED run for UI purposes — honest,
      // never a fabricated native success.
      if (!wizardDisposed) {
        jobError = e instanceof Error ? e.message : String(e);
        jobResult = { outcome: 'failed', statusWriteFailed: false };
      }
    } finally {
      unlisten?.();
      if (!wizardDisposed) jobRunning = false;
    }
  }

  function show(path: string) {
    void revealItemInDir(path);
  }

  const escrowStepOk = $derived(
    (escrowVerified && sheetConfirmed) || (alreadyEscrowed && skipEscrow),
  );
  const scheduleStepOk = $derived(scheduleInstalled || !schedSupported);

  async function ensureNonMacFolderConfigured(): Promise<boolean> {
    if (schedSupported || kind !== 'folder' || !folderPath) return true;
    if (persistedFolderPath === folderPath) return true;
    folderSaveError = null;
    folderSaveBusy = true;
    try {
      const committed = await backupConfigureFolder(folderPath);
      if (!wizardDisposed) {
        if (typeof settings.applyCommitted === 'function') {
          settings.applyCommitted(committed);
        } else {
          await settings.load();
        }
        persistedFolderPath = folderPath;
        savedConfig = null;
        hasStoredToken = false;
        storedAgentUrl = '';
        storedQualificationConfigured = false;
      }
      return true;
    } catch (e) {
      if (!wizardDisposed) {
        folderSaveError = e instanceof Error ? e.message : String(e);
      }
      return false;
    } finally {
      if (!wizardDisposed) {
        folderSaveBusy = false;
      }
    }
  }

  async function next() {
    if (folderSaveBusy) return;
    if (step === 'destination' && destOk) {
      if (!(await ensureNonMacFolderConfigured())) return;
      step = 'escrow';
    } else if (step === 'escrow' && escrowStepOk) {
      step = 'schedule';
    } else if (step === 'schedule' && scheduleStepOk) {
      if (!(await ensureNonMacFolderConfigured())) return;
      step = 'firstrun';
    }
  }
  function back() {
    if (step === 'escrow') step = 'destination';
    else if (step === 'schedule') step = 'escrow';
    else if (step === 'firstrun') step = 'schedule';
  }
</script>

<div class="wizard" class:embedded>
  <div class="progress" aria-hidden="true">
    {#each STEPS as s, i (s.id)}
      <span class="pip" class:done={i < stepIndex} class:current={i === stepIndex}></span>
    {/each}
    <span class="progress-label">
      Step {stepIndex + 1} of {STEPS.length} · {STEPS[stepIndex].label}
    </span>
  </div>

  {#if step === 'destination'}
    <h4>Where should your backups live?</h4>
    <p class="hint">
      Backups are encrypted — they contain no patient-identifying filenames — so an external
      drive or a cloud-synced folder is safe to carry around.
    </p>
    <div class="cards">
      <button class="card" class:selected={kind === 'folder'} onclick={chooseFolderDest}>
        <strong>USB or external drive</strong>
        <span>Plug in a drive and pick it. Unplug it between backups for the strongest protection.</span>
        {#if kind === 'folder' && folderPath}
          <code>{folderPath}</code>
        {/if}
      </button>
      <button class="card" class:selected={kind === 'folder'} onclick={chooseFolderDest}>
        <strong>Folder on this Mac or a network drive</strong>
        <span>Any folder — including one that syncs to iCloud Drive or Dropbox.</span>
        {#if kind === 'folder' && folderPath}
          <code>{folderPath}</code>
        {/if}
      </button>
      <button
        class="card"
        class:selected={kind === 'agent'}
        onclick={() => {
          folderProbeSeq++;
          probing = false;
          kind = 'agent';
        }}
      >
        <strong>Backup server (advanced)</strong>
        <span>An append-only server you run on another machine. Strongest ransomware protection.</span>
      </button>
    </div>
    {#if probing}<p class="hint">Checking the folder…</p>{/if}
    {#if probe && kind === 'folder'}
      {#if probe.writable}
        <p class="ok">
          ✓ FerriScribe can write here{probe.freeBytes != null
            ? ` · ${Math.round(probe.freeBytes / 1e9)} GB free`
            : ''}
        </p>
      {:else}
        <p class="err">✗ {probe.problem ?? 'Folder is not usable.'}</p>
      {/if}
    {/if}
    {#if folderSaveError && kind === 'folder'}
      <p class="err" role="alert" data-testid="folder-save-error">{folderSaveError}</p>
    {/if}
    {#if kind === 'agent'}
      <div class="form-group">
        <label for="wiz-url" class="form-label">Target URL</label>
        <input
          id="wiz-url"
          class="text-input"
          type="text"
          bind:value={agentUrl}
          oninput={invalidateAgentEdit}
          placeholder="https://backup.example.com"
        />
        <label for="wiz-token" class="form-label">Append token</label>
        <input
          id="wiz-token"
          class="text-input"
          type="password"
          bind:value={agentToken}
          oninput={invalidateAgentEdit}
          placeholder="paste token"
          autocomplete="off"
        />
        <label for="wiz-trust" class="form-label">Admin trust export (nonsecret qualification JSON)</label>
        <textarea
          id="wiz-trust"
          class="text-input"
          rows="4"
          bind:value={trustExport}
          oninput={invalidateAgentEdit}
          placeholder="Paste the admin trust export JSON here (nonsecret)"
          spellcheck="false"
        ></textarea>
        <p class="hint">
          Provided by whoever operates the backup server. Nonsecret: it names the target's
          identity and the verifier's epoch — it never contains a verifier or admin token.
        </p>
        <div class="agent-actions">
          <button class="btn-secondary" onclick={testAgent} disabled={agentTesting}>
            {agentTesting ? 'Testing…' : 'Test connection'}
          </button>
          <!-- Stage07 B2b2: explicit save — works WITHOUT installing any
               schedule; a blank token keeps the stored one (same target). -->
          <button
            class="btn-secondary"
            onclick={saveTargetConfig}
            disabled={savingConfig || !agentUrl.trim() || !trustExport.trim()}
            data-testid="save-target-config"
          >
            {savingConfig ? 'Saving…' : 'Save target configuration'}
          </button>
        </div>
        {#if agentProbe}
          {#if agentProbe.ok}
            <p class="ok">
              ✓ Backup server reachable{agentProbe.qualified === true
                ? ' · target presented qualified capabilities matching the trust export'
                : agentProbe.qualified === false
                  ? ' · NOT qualified (capabilities do not match the trust export)'
                  : ''}
              .
            </p>
          {:else}
            <p class="err">✗ {agentProbe.problem}</p>
          {/if}
        {/if}
        {#if savedConfig}
          <p class="ok" role="status" data-testid="saved-config">
            ✓ Target configuration saved (target {savedConfig.targetId.slice(0, 8)}… ·
            {savedConfig.scope} scope) — no schedule was installed.
          </p>
        {/if}
        {#if saveError}<p class="err" role="alert" data-testid="save-error">{saveError}</p>{/if}
        {#if !destOk}
          <p class="hint" data-testid="agent-save-required-hint">
            Save the target configuration before continuing.
          </p>
        {/if}
        <p class="hint">Token stored encrypted; never shown again after saving.</p>
      </div>
    {/if}
  {:else if step === 'escrow'}
    <h4>Print your recovery key</h4>
    <p class="hint">
      This sheet is the only thing that can unlock your backups on a new machine. Print it and
      keep it somewhere safe away from this computer (a fire-safe is ideal).
    </p>
    {#if alreadyEscrowed && !escrowResult}
      <p class="ok">✓ A recovery key is already set up on this Mac.</p>
      <label class="confirm">
        <input type="checkbox" bind:checked={skipEscrow} />
        I still have my printed recovery sheet
      </label>
      <p class="hint">
        Confirm you still have your printed recovery sheet to continue, or write replacement
        recovery files below — the key stays the same, so print and replace the old sheet.
      </p>
    {/if}
    {#if !escrowResult && !(alreadyEscrowed && skipEscrow)}
      <div class="form-group">
        <button class="btn-secondary" onclick={chooseEscrowDir}>
          {escrowDir ? 'Change folder…' : 'Choose where to save the recovery files…'}
        </button>
        {#if escrowDir}<code>{escrowDir}</code>{/if}
        <button
          class="btn-primary"
          onclick={runEscrow}
          disabled={!escrowDir.trim() || escrowBusy}
        >
          {escrowBusy ? 'Writing…' : 'Generate recovery files'}
        </button>
      </div>
    {:else if escrowResult}
      {#if escrowVerified}
        <p class="ok" role="status">✓ Recovery files written and verified.</p>
      {/if}
      <ul class="artifact-list">
        <li>
          <code>{escrowResult.sheetPath}</code> — print this
          <button class="link-btn" onclick={() => show(escrowResult!.sheetPath)}>
            show in Finder
          </button>
        </li>
        <li>
          <code>{escrowResult.usbPath}</code> — copy to an offline USB stick (optional but
          recommended)
          <button class="link-btn" onclick={() => show(escrowResult!.usbPath)}>
            show in Finder
          </button>
        </li>
      </ul>
      <label class="confirm">
        <input type="checkbox" bind:checked={sheetConfirmed} />
        I've printed the sheet and put it somewhere safe away from this computer.
      </label>
    {/if}
    {#if escrowError}
      <p class="err" role="alert" data-testid="escrow-error">{escrowError}</p>
    {/if}
  {:else if step === 'schedule'}
    <h4>When should backups run?</h4>
    {#if schedSupported}
      <p class="hint">
        Daily, even when FerriScribe is closed. If the computer is asleep at that time, the backup
        runs when it wakes. {kind === 'folder'
          ? 'Connect your drive before then — or any time; plugging it in triggers a catch-up backup.'
          : ''}
      </p>
      <div class="form-group">
        <label for="wiz-time" class="form-label">Time</label>
        <input id="wiz-time" class="text-input time" type="time" bind:value={time} />
        <button class="btn-primary" onclick={installSchedule} disabled={scheduleBusy}>
          {scheduleBusy ? 'Scheduling…' : scheduleInstalled ? 'Re-schedule' : 'Turn on daily backups'}
        </button>
        {#if scheduleInstalled}<p class="ok" role="status">✓ Daily backups scheduled.</p>{/if}
        {#if scheduleError}<p class="err" role="alert">{scheduleError}</p>{/if}
      </div>
    {:else}
      <p class="hint">
        Scheduled backups are macOS-only in this build. Your protection still works — run
        "Back up now" on the next screen (and any time from Settings → Backup). For an
        unattended schedule on Linux, see the README's systemd timer instructions.
      </p>
      {#if kind === 'folder' && persistedFolderPath}
        <p class="ok" role="status" data-testid="folder-configured">
          ✓ Backup folder saved: <code>{persistedFolderPath}</code>
        </p>
      {/if}
      {#if folderSaveError}
        <p class="err" role="alert" data-testid="folder-save-error">{folderSaveError}</p>
      {/if}
    {/if}
  {:else}
    <h4>First backup + safety test</h4>
    <p class="hint">
      This runs a real backup now, then proves it can be restored — automatically. If both pass,
      your data is protected.
    </p>
    <button class="btn-primary" onclick={runFirstBackup} disabled={jobRunning}>
      {jobRunning ? 'Running…' : 'Back up now'}
    </button>
    {#if jobLines.length > 0}
      <div class="job-log" aria-live="polite">
        {#each jobLines as line, i (i)}
          <div class="job-line {line.kind}">
            {line.kind === 'ok' ? '✓' : line.kind === 'fail' ? '✗' : '·'} {line.line}
          </div>
        {/each}
      </div>
    {/if}
    {#if jobResult?.outcome === 'verified' && !jobResult.statusWriteFailed}
      <p class="ok" role="status" data-testid="verified-message">
        ✓ Your data is backed up and a test restore passed.
      </p>
    {:else if jobResult?.outcome === 'awaitingVerification' && !jobResult.statusWriteFailed}
      <!-- Stage09 P3: queued/awaitingVerification is NEUTRAL pending —
           no .ok green and no ✓ success glyph (those stay reserved for
           a verified drill pass); the honest "not verified yet" text
           is the cue. -->
      <p class="pending" role="status" data-testid="queued-message">
        Upload queued — the backup server's independent verifier will confirm it. Not
        verified yet; check Settings → Backup after the verifier runs.
      </p>
    {:else if jobResult?.outcome === 'skipped'}
      <p class="err" role="alert" data-testid="skipped-message">
        ⏳ Another backup was already running — this one was skipped. Try again shortly.
      </p>
    {:else if jobResult}
      {#if jobResult.statusWriteFailed}
        <!-- Stage09 P4: the run's outcome is UNCERTAIN in its recorded
             state — never a completion affordance. Warning + same-screen
             read-only refresh + rerun; remounting or refreshing can
             never repair the failed write. -->
        <p class="err" role="alert" data-testid="status-write-failed">
          ⚠ The backup ran, but saving its status FAILED — this screen cannot confirm
          the run was recorded. Refresh reads the saved state; run the backup again to
          replace the uncertain attempt.
        </p>
        <div class="swf-recovery">
          <button
            class="btn-secondary"
            onclick={refreshBackupStatus}
            disabled={statusRefreshing}
            data-testid="refresh-backup-status"
          >
            {statusRefreshing ? 'Refreshing…' : 'Refresh backup status'}
          </button>
          {#if statusRefresh}
            <p class="pending" role="status" data-testid="refreshed-status">
              Saved status now shows: {statusRefresh.detail}
              {statusRefresh.fresh ? '(retention-qualified)' : '(not retention-qualified)'}
            </p>
          {/if}
          {#if refreshError}
            <p class="err" role="alert" data-testid="refresh-error">
              Couldn't read the saved status: {refreshError} — try Refresh again, or run
              the backup again.
            </p>
          {/if}
          <p class="hint">
            Refreshing cannot repair the failed status write — only a new backup run
            records a fresh result.
          </p>
        </div>
      {:else}
        <p class="err" role="alert" data-testid="failed-message">
          ✗ {jobError ? `${jobError} ` : 'The backup or its test failed — see the log above.'}
          {kind === 'folder' ? 'If the drive was unplugged, connect it and try again.' : ''}
        </p>
      {/if}
    {/if}
  {/if}

  <div class="nav">
    {#if step !== 'destination'}
      <button
        class="btn-secondary"
        onclick={back}
        disabled={jobRunning || scheduleBusy || escrowBusy || folderSaveBusy || savingConfig}
      >
        Back
      </button>
    {/if}
    <!-- Stage09 P4: a status-write-failed result NEVER exposes Done or
         invokes onDone — for EITHER outcome (verified or queued). Only
         a NEW actual run without a status-write failure re-enables the
         ordinary completion (queued Done = leave setup, NOT verified). -->
    {#if step === 'firstrun' && jobResult !== null && !jobResult.statusWriteFailed && (jobResult.outcome === 'verified' || jobResult.outcome === 'awaitingVerification')}
      <button class="btn-primary" onclick={() => onDone?.()} disabled={doneDisabled}>
        {doneDisabled ? 'Finishing…' : 'Done'}
      </button>
    {:else if step !== 'firstrun'}
      <button
        class="btn-primary"
        onclick={() => void next()}
        disabled={folderSaveBusy ||
          (step === 'destination' && !destOk) ||
          (step === 'escrow' && !escrowStepOk) ||
          (step === 'schedule' && !scheduleStepOk)}
      >
        {folderSaveBusy ? 'Saving…' : 'Continue'}
      </button>
    {/if}
  </div>
</div>

<style>
  .wizard {
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .progress {
    display: flex;
    align-items: center;
    gap: 6px;
    /* Stage09 P5: the pip row + label wrap at 320px/200% (160 CSS px)
       instead of pushing the label off-screen. */
    flex-wrap: wrap;
  }
  .pip {
    width: 22px;
    height: 4px;
    border-radius: 2px;
    background: var(--border);
  }
  .pip.done {
    background: var(--accent);
  }
  .pip.current {
    background: var(--accent);
    opacity: 0.55;
  }
  .progress-label {
    font-size: 11px;
    /* Stage09 P6: the inherited --text-muted measured 3.321:1 light /
       2.693:1 dark at 11px — below the 4.5:1 floor. --text-secondary
       measured 8.176:1 (light) / 5.525:1 (dark) in the Stage04/07
       acceptance runs. Scoped here, no global palette change. */
    color: var(--text-secondary);
    margin-left: 6px;
  }
  h4 {
    margin: 0;
    font-size: 15px;
  }
  .hint {
    font-size: 12px;
    /* Stage09 P6: same scoped repair as .progress-label (was
       --text-muted at 3.321:1 light / 2.693:1 dark). */
    color: var(--text-secondary);
    line-height: 1.5;
    margin: 0;
    overflow-wrap: anywhere;
  }
  .cards {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .card {
    text-align: left;
    padding: 10px 12px;
    background: transparent;
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    cursor: pointer;
    display: flex;
    flex-direction: column;
    gap: 3px;
    color: var(--text-primary);
  }
  .card.selected {
    border-color: var(--accent);
  }
  .card span {
    font-size: 12px;
    color: var(--text-secondary);
  }
  .card code {
    font-size: 11px;
    /* Stage09 P5: long folder paths wrap inside the card. */
    overflow-wrap: anywhere;
  }
  .form-group {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .agent-actions {
    display: flex;
    gap: 8px;
    flex-wrap: wrap;
  }
  textarea.text-input {
    font-family: ui-monospace, monospace;
    font-size: 11px;
    resize: vertical;
  }
  .form-label {
    font-size: 12px;
    font-weight: 600;
  }
  .text-input {
    padding: 8px 10px;
    background: var(--bg-tertiary, #374151);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    color: var(--text-primary);
  }
  .text-input.time {
    width: 120px;
  }
  .ok {
    color: var(--success-text);
    font-size: 13px;
    margin: 4px 0;
    overflow-wrap: anywhere;
  }
  .pending {
    /* Stage09 P3: neutral pending cue — --text-secondary measures
       8.176:1 light / 5.525:1 dark; deliberately NOT the success green
       and carrying no ✓ glyph. */
    color: var(--text-secondary);
    font-size: 13px;
    margin: 4px 0;
    overflow-wrap: anywhere;
  }
  .err {
    color: var(--danger-text);
    font-size: 13px;
    margin: 4px 0;
    overflow-wrap: anywhere;
  }
  .swf-recovery {
    /* Stage09 P4: the same-screen recovery affordances under a
       status-write failure. */
    display: flex;
    flex-direction: column;
    gap: 6px;
    align-items: flex-start;
  }
  .artifact-list {
    margin: 8px 0;
    padding-left: 18px;
    font-size: 12px;
  }
  .artifact-list code {
    font-size: 11px;
    /* Stage09 P5: escrow/trust-export paths wrap instead of forcing
       horizontal overflow at narrow zoomed widths. */
    overflow-wrap: anywhere;
  }
  .confirm {
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: 13px;
  }
  .nav {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
    margin-top: 6px;
    /* Stage09 P5: Back/Done wrap instead of clipping at 160 CSS px. */
    flex-wrap: wrap;
  }
  .btn-secondary {
    padding: 8px 16px;
    background: transparent;
    color: var(--text-primary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    cursor: pointer;
  }
  .btn-primary {
    padding: 8px 16px;
    background: var(--accent-solid);
    color: var(--text-inverse);
    border: none;
    border-radius: var(--radius-md);
    cursor: pointer;
    font-weight: 500;
  }
  .btn-primary:hover:not(:disabled) {
    background: var(--accent-solid-hover);
  }
  .btn-primary:disabled,
  .btn-secondary:disabled {
    opacity: 0.5;
    cursor: default;
  }
  .link-btn {
    background: none;
    border: none;
    color: var(--accent-solid);
    cursor: pointer;
    font-size: 11px;
    padding: 0 4px;
    text-decoration: underline;
  }
  .job-log {
    font-family: ui-monospace, monospace;
    font-size: 11px;
    background: var(--bg-tertiary, #1f2937);
    border-radius: var(--radius-sm);
    padding: 8px 10px;
    max-height: 180px;
    overflow-y: auto;
  }
  .job-line.ok {
    color: var(--success-text);
  }
  .job-line.fail {
    color: var(--danger-text);
  }
  /* Stage11 P6: the inherited --text-muted step text measured 2.801:1 light
     / 2.124:1 dark on the .job-log --bg-tertiary surface (sealed Stage09
     rendered gate) — below the 4.5:1 WCAG AA floor for this meaningful 11px
     live-region progress text. Scoped to THIS rule only: --text-primary
     measures 13.009:1 light / 7.628:1 dark on the same tertiary surface.
     Background, size, layout and distinct ok/fail cues unchanged. */
  .job-line.step {
    color: var(--text-primary);
  }
</style>
