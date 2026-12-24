<script lang="ts">
  import { onMount, tick, untrack } from 'svelte';
  import { open } from '@tauri-apps/plugin-dialog';
  import { revealItemInDir } from '@tauri-apps/plugin-opener';
  import { settings } from '../../stores/settings.svelte';
  import { backupStatusStore } from '../../stores/backupStatus.svelte';
  import { formatError } from '../../types/errors';
  import { formatBytesHuman } from '../../utils/backupErrors';
  import {
    backupConfigureFolder,
    checkBackupSameVolume,
    configureBackupAgent,
    deleteEscrowArtifact,
    describeWhen,
    escrowInit,
    escrowVerify,
    getBackupStatus,
    getEscrowPrintContent,
    installBackupSchedule,
    onBackupJobEvent,
    parseTimeOfDay,
    runBackupNow,
    testBackupAgent,
    testBackupDestination,
    uninstallBackupSchedule,
    type AgentProbe,
    type BackupJobEvent,
    type BackupJobResult,
    type DestinationProbe,
    type SameVolumeCheck,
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

  // Cross-platform OS-aware labels (never hardcode "Mac"/"Finder" on Windows/Linux).
  function detectPlatform(): 'mac' | 'windows' | 'linux' {
    if (typeof navigator === 'undefined') return 'mac';
    const ua = `${navigator.platform ?? ''} ${navigator.userAgent ?? ''}`.toLowerCase();
    if (ua.includes('win')) return 'windows';
    if (ua.includes('mac')) return 'mac';
    if (ua.includes('linux')) return 'linux';
    return 'mac';
  }
  const platform = detectPlatform();
  const fileManagerLabel =
    platform === 'mac' ? 'Finder' : platform === 'windows' ? 'File Explorer' : 'file manager';

  let step = $state<Step>('destination');
  let kind = $state<'folder' | 'agent' | null>(null);
  /** Distinct UI selection between USB drive vs local/cloud folder (both save as 'folder'). */
  let folderSubtype = $state<'usb' | 'local-folder' | null>(null);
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
  let trustFileInput: HTMLInputElement | undefined = $state();
  let savingConfig = $state(false);
  let saveError = $state<string | null>(null);
  let savedConfig = $state<{ targetId: string; scope: string; url: string } | null>(null);
  let folderSaveBusy = $state(false);
  let folderSaveError = $state<string | null>(null);
  let persistedFolderPath = $state<string | null>(null);
  let folderProbeSeq = 0;
  let agentProbeSeq = 0;
  let sameVolumeSeq = 0;

  let escrowDir = $state('');
  let escrowBusy = $state(false);
  let escrowResult = $state<{ sheetPath: string; usbPath: string; recoveryDomain?: string } | null>(
    null,
  );
  let escrowVerified = $state(false);
  let escrowError = $state<string | null>(null);
  let sheetConfirmed = $state(false);
  let sameVolumeCheck = $state<SameVolumeCheck | null>(null);
  let sameVolumeChecking = $state(false);
  let sameVolumeCheckedPair = $state<string | null>(null);
  let sameVolumeAcknowledged = $state(false);
  /** When Backup Server needs a recovery key first, return to Step 1 after creating it. */
  let returnToAgentAfterEscrow = $state(false);
  let recoveryDomain = $state<string | null>(null);
  let copiedDomain = $state(false);

  // Direct in-app recovery sheet printing (monotonic seq + afterprint/60s/step-change/unmount cleanup)
  const PRINT_FALLBACK_CLEANUP_MS = 60_000;
  let printSeq = 0;
  let printBusy = $state(false);
  let printSheetText = $state<string | null>(null);
  let printError = $state<string | null>(null);
  let printFallbackTimer: ReturnType<typeof setTimeout> | null = null;
  let afterPrintHandler: (() => void) | null = null;

  /**
   * Mount the recovery print sheet directly under `document.body` so `@media print`
   * can hide `#app` completely and paginate the sheet in normal static flow without
   * being clipped by Settings' `overflow: hidden` / `container-type: inline-size` modal.
   */
  function portalToBody(node: HTMLElement) {
    if (typeof document !== 'undefined' && document.body) {
      document.body.appendChild(node);
    }
    return {
      destroy() {
        node.remove();
      },
    };
  }

  // Post-confirmation local cleanup tracking BOTH .txt and .escrow artifacts
  let sheetRemoved = $state(false);
  let usbRemoved = $state(false);
  let removeBusy = $state(false);
  let removeError = $state<string | null>(null);

  function clearPrintSheet() {
    if (printFallbackTimer !== null) {
      clearTimeout(printFallbackTimer);
      printFallbackTimer = null;
    }
    if (afterPrintHandler && typeof window !== 'undefined') {
      window.removeEventListener('afterprint', afterPrintHandler);
      afterPrintHandler = null;
    }
    if (typeof document !== 'undefined') {
      document.body.classList.remove('printing-recovery-sheet');
    }
    printSheetText = null;
    printBusy = false;
  }

  async function handlePrintRecoverySheet() {
    if (printBusy) return;
    const seq = ++printSeq;
    clearPrintSheet();
    printError = null;
    printBusy = true;
    try {
      const sheet = await getEscrowPrintContent();
      if (wizardDisposed || seq !== printSeq) return;
      printSheetText = sheet;
      await tick();
      if (wizardDisposed || seq !== printSeq) {
        clearPrintSheet();
        return;
      }
      if (typeof document !== 'undefined') {
        document.body.classList.add('printing-recovery-sheet');
      }
      const onAfterPrint = () => {
        if (seq === printSeq) clearPrintSheet();
      };
      afterPrintHandler = onAfterPrint;
      if (typeof window !== 'undefined') {
        window.addEventListener('afterprint', onAfterPrint, { once: true });
      }
      printFallbackTimer = setTimeout(() => {
        if (seq === printSeq) clearPrintSheet();
      }, PRINT_FALLBACK_CLEANUP_MS);
      if (typeof window !== 'undefined' && typeof window.print === 'function') {
        // On macOS, Tauri overrides `window.print()` with an async IPC invoke
        // (`plugin:webview|print`), so await any returned Promise to surface errors.
        await Promise.resolve(window.print() as unknown);
      } else {
        throw new Error('Printing is not available in this window.');
      }
    } catch (e) {
      if (seq === printSeq) {
        clearPrintSheet();
        if (!wizardDisposed) {
          printError = formatError(e) || 'Could not prepare the recovery sheet for printing.';
        }
      }
    } finally {
      if (!wizardDisposed && seq === printSeq) printBusy = false;
    }
  }

  async function handleRemoveLocalEscrowFiles() {
    if (!escrowResult || removeBusy || !sheetConfirmed) return;
    removeBusy = true;
    removeError = null;
    const errors: string[] = [];
    try {
      if (!sheetRemoved) {
        try {
          await deleteEscrowArtifact(escrowResult.sheetPath);
          if (!wizardDisposed) sheetRemoved = true;
        } catch (e) {
          errors.push(`recovery sheet: ${formatError(e) || 'could not remove'}`);
        }
      }
      if (!usbRemoved) {
        try {
          await deleteEscrowArtifact(escrowResult.usbPath);
          if (!wizardDisposed) usbRemoved = true;
        } catch (e) {
          errors.push(`USB key file: ${formatError(e) || 'could not remove'}`);
        }
      }
      if (!wizardDisposed && errors.length > 0) {
        removeError = `Could not remove all local files (${errors.join('; ')}).`;
      }
    } finally {
      if (!wizardDisposed) removeBusy = false;
    }
  }

  function inferJobPhase(e: BackupJobEvent): 'preparing' | 'copying' | 'verifying' | 'skipped' {
    if (e.phase) return e.phase;
    const lower = e.line.toLowerCase();
    if (lower.includes('skipped')) return 'skipped';
    if (lower.includes('drill') || lower.includes('verif')) return 'verifying';
    if (lower.includes('push') || lower.includes('upload') || lower.includes('copy')) return 'copying';
    return 'preparing';
  }

  const wizardJobSteps = $derived.by(() => {
    const destLabel =
      kind === 'agent'
        ? 'backup server'
        : folderPath
          ? `“${folderPath.split(/[/\\]/).filter(Boolean).pop() ?? 'backup folder'}”`
          : 'backup folder';
    const phasesSeen = new Set(jobLines.map(inferJobPhase));
    const phasesFailed = new Set(jobLines.filter((l) => l.kind === 'fail').map(inferJobPhase));
    const hasFailed =
      jobResult?.outcome === 'failed' || phasesFailed.size > 0;
    const lastPhase = jobLines.length > 0 ? inferJobPhase(jobLines[jobLines.length - 1]) : null;
    const phaseState = (
      id: 'preparing' | 'copying' | 'verifying',
      nextIds: Array<'copying' | 'verifying'>,
    ): 'done' | 'active' | 'fail' | 'pending' => {
      if (phasesFailed.has(id) || (hasFailed && lastPhase === id)) return 'fail';
      if (!jobRunning && jobResult && jobResult.outcome !== 'failed' && jobResult.outcome !== 'skipped') {
        if (phasesSeen.has(id) || id === 'preparing') return 'done';
      }
      if (nextIds.some((n) => phasesSeen.has(n))) return 'done';
      if (phasesSeen.has(id)) {
        if (!jobRunning) return 'done';
        return 'active';
      }
      if (jobRunning && id === 'preparing' && jobLines.length === 0) return 'active';
      return 'pending';
    };
    return [
      { id: 'preparing', label: 'Preparing encrypted copy…', state: phaseState('preparing', ['copying', 'verifying']) },
      { id: 'copying', label: `Copying to ${destLabel}…`, state: phaseState('copying', ['verifying']) },
      {
        id: 'verifying',
        label:
          kind === 'agent'
            ? 'Checking upload status on backup server…'
            : 'Verifying backup can be restored…',
        state: phaseState('verifying', []),
      },
    ];
  });

  let time = $state('03:30');
  let scheduleBusy = $state(false);
  let scheduleError = $state<string | null>(null);
  let scheduleInstalled = $state(false);
  let existingScheduleInstalled = $state(false);
  let manualOnlyChosen = $state(false);

  let jobLines = $state<BackupJobEvent[]>([]);
  let jobRunning = $state(false);
  // Stage07 B2b2: the structured run outcome — queued/verified/failed/
  // skipped are DIFFERENT truths, never one boolean.
  let jobResult = $state<BackupJobResult | null>(null);
  let jobError = $state<string | null>(null);

  let statusRefresh = $state<{ detail: string; fresh: boolean } | null>(null);
  let refreshSeq = 0;
  let statusRefreshing = $state(false);
  let refreshError = $state<string | null>(null);
  let wizardDisposed = false;
  let backupEventUnlisten: (() => void) | null = null;

  function detachBackupEventListener() {
    const fn = backupEventUnlisten;
    backupEventUnlisten = null;
    fn?.();
  }

  onMount(() => {
    return () => {
      wizardDisposed = true;
      printSeq++;
      clearPrintSheet();
      detachBackupEventListener();
    };
  });

  async function refreshBackupStatus() {
    const seq = ++refreshSeq;
    statusRefreshing = true;
    refreshError = null;
    try {
      const s = await backupStatusStore.refresh();
      if (wizardDisposed || seq !== refreshSeq) return;
      if (!s) {
        if (backupStatusStore.error) {
          statusRefresh = null;
          refreshError = backupStatusStore.error;
        }
        return;
      }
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
      refreshError = formatError(e) || 'Could not read saved backup status.';
    } finally {
      if (!wizardDisposed && seq === refreshSeq) statusRefreshing = false;
    }
  }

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
        existingScheduleInstalled = status.scheduleInstalled;
        hasStoredToken = status.hasAppendToken;
        storedQualificationConfigured = status.sourceQualificationConfigured;
        if (status.recoveryDomain) {
          recoveryDomain = status.recoveryDomain;
        }
        const cfgUrl = (settings.state.backup_target_url ?? status.targetUrl ?? '').trim();
        if (status.destinationKind === 'agent' && cfgUrl) {
          storedAgentUrl = cfgUrl;
        }
        if (kind === null && status.destinationKind === 'agent') {
          kind = 'agent';
          agentUrl = cfgUrl;
        }
      } catch {
        // Status fetch failing must not block the wizard.
      }
    })();
  });

  $effect(() => {
    if (step !== 'escrow') {
      untrack(() => {
        if (printSheetText !== null || printBusy) {
          printSeq++;
          clearPrintSheet();
        }
      });
    }
  });

  const stepIndex = $derived(STEPS.findIndex((s) => s.id === step));

  async function pickFolder(defaultPath?: string): Promise<string | null> {
    const selected = await open({ directory: true, defaultPath });
    return typeof selected === 'string' ? selected : null;
  }

  async function chooseFolderDest(subtype: 'usb' | 'local-folder') {
    const seq = ++folderProbeSeq;
    probe = null;
    folderSaveError = null;
    persistedFolderPath = null;
    manualOnlyChosen = false;
    const p = await pickFolder();
    if (wizardDisposed || seq !== folderProbeSeq) return;
    if (!p) return;
    folderPath = p;
    kind = 'folder';
    folderSubtype = subtype;
    // Invalidate any prior same-volume check since the backup destination changed.
    sameVolumeSeq++;
    sameVolumeCheck = null;
    sameVolumeCheckedPair = null;
    sameVolumeChecking = false;
    sameVolumeAcknowledged = false;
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
        problem: formatError(e) || 'Could not check that folder.',
        isInsideAppData: false,
        isRemovableVolume: null,
        estimatedBackupBytes: null,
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

  function handleTrustFileChange(event: Event) {
    const input = event.currentTarget as HTMLInputElement;
    const file = input.files?.[0];
    if (!file) return;
    const reader = new FileReader();
    reader.onload = () => {
      if (typeof reader.result === 'string' && !wizardDisposed) {
        trustExport = reader.result;
        invalidateAgentEdit();
      }
    };
    reader.onerror = () => {
      if (!wizardDisposed) saveError = 'Could not read the selected trust export file.';
    };
    reader.readAsText(file);
    input.value = '';
  }

  async function copyRecoveryDomain() {
    if (!recoveryDomain) return;
    try {
      await navigator.clipboard.writeText(recoveryDomain);
      copiedDomain = true;
      setTimeout(() => (copiedDomain = false), 1500);
    } catch {
      // Clipboard may be unavailable; domain remains selectable in <code>.
    }
  }

  async function testAgent() {
    const seq = ++agentProbeSeq;
    agentProbe = null;
    agentTesting = true;
    try {
      const res = await testBackupAgent(
        agentUrl,
        agentToken,
        trustExport.trim() ? trustExport.trim() : null,
      );
      if (wizardDisposed || seq !== agentProbeSeq) return;
      agentProbe = res;
    } catch (e) {
      if (wizardDisposed || seq !== agentProbeSeq) return;
      agentProbe = { ok: false, problem: formatError(e) || 'Could not reach the backup server.' };
    } finally {
      if (!wizardDisposed && seq === agentProbeSeq) agentTesting = false;
    }
  }

  const agentMatchesStored = $derived(
    storedAgentUrl.length > 0 && normalizeUrl(agentUrl) === normalizeUrl(storedAgentUrl),
  );
  const canRotateTokenWithoutTrustJson = $derived(
    agentMatchesStored && storedQualificationConfigured && agentToken.trim().length > 0,
  );
  const canSaveTargetConfig = $derived(
    !savingConfig &&
      agentUrl.trim().length > 0 &&
      (trustExport.trim().length > 0 || canRotateTokenWithoutTrustJson),
  );

  // Stage07 B2b2: persist destination + expectations WITHOUT installing
  // any schedule — one backend transaction; blank token keeps the stored
  // credential for the SAME target; blank trust export keeps stored
  // expectations when rotating the token for the SAME already-qualified URL.
  async function saveTargetConfig() {
    saveError = null;
    savedConfig = null;
    savingConfig = true;
    const urlToSave = agentUrl.trim();
    try {
      const r = await configureBackupAgent(
        urlToSave,
        agentToken.trim() ? agentToken.trim() : null,
        trustExport.trim() ? trustExport.trim() : null,
      );
      // Backend commit already landed — refresh shared global stores BEFORE
      // checking disposal so closing Settings mid-save never leaves stale
      // Protected status behind.
      void backupStatusStore.refresh();
      const settingsReload = settings.load();
      if (wizardDisposed) {
        void settingsReload;
        return;
      }
      savedConfig = { targetId: r.targetId, scope: r.scope, url: urlToSave };
      storedAgentUrl = urlToSave;
      storedQualificationConfigured = true;
      hasStoredToken = true;
      agentToken = '';
      await settingsReload;
    } catch (e) {
      if (!wizardDisposed) {
        saveError = formatError(e) || 'Could not save backup server settings.';
      }
    } finally {
      if (!wizardDisposed) savingConfig = false;
    }
  }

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
    if (kind === 'agent') {
      if (agentUrl.trim().length === 0) return false;
      return agentSavedForCurrentUrl || agentAlreadyConfigured;
    }
    return false;
  });

  const tightSpaceWarning = $derived.by(() => {
    if (!probe || probe.freeBytes == null || probe.estimatedBackupBytes == null) return false;
    if (probe.estimatedBackupBytes <= 0) return false;
    return probe.freeBytes < probe.estimatedBackupBytes * 2;
  });

  const requiresSameVolumeCheck = $derived(
    kind === 'folder' && folderPath.length > 0 && escrowDir.trim().length > 0,
  );
  const currentSameVolumePair = $derived(
    requiresSameVolumeCheck ? `${escrowDir.trim()}\0${folderPath}` : null,
  );
  const sameVolumePending = $derived(
    requiresSameVolumeCheck &&
      (sameVolumeChecking || sameVolumeCheckedPair !== currentSameVolumePair),
  );
  const sameVolumeRisk = $derived(
    sameVolumeCheck !== null &&
      !sameVolumePending &&
      (sameVolumeCheck.sameVolume === true || sameVolumeCheck.overlapsPath),
  );
  const sameVolumeUnknown = $derived(
    requiresSameVolumeCheck &&
      !sameVolumePending &&
      sameVolumeCheck !== null &&
      sameVolumeCheck.sameVolume === null &&
      !sameVolumeCheck.overlapsPath,
  );

  async function refreshSameVolumeCheck(candidateEscrowDir: string): Promise<SameVolumeCheck | null> {
    const seq = ++sameVolumeSeq;
    const trimmed = candidateEscrowDir.trim();
    sameVolumeCheck = null;
    sameVolumeCheckedPair = null;
    sameVolumeAcknowledged = false;
    if (kind !== 'folder' || !folderPath || !trimmed) {
      sameVolumeChecking = false;
      return null;
    }
    const pair = `${trimmed}\0${folderPath}`;
    sameVolumeChecking = true;
    try {
      const check = await checkBackupSameVolume(trimmed, folderPath);
      if (wizardDisposed || seq !== sameVolumeSeq) return null;
      sameVolumeCheck = check;
      sameVolumeCheckedPair = pair;
      return check;
    } catch {
      if (wizardDisposed || seq !== sameVolumeSeq) return null;
      const fallback: SameVolumeCheck = { sameVolume: null, overlapsPath: false };
      sameVolumeCheck = fallback;
      sameVolumeCheckedPair = pair;
      return fallback;
    } finally {
      if (!wizardDisposed && seq === sameVolumeSeq) {
        sameVolumeChecking = false;
      }
    }
  }

  async function chooseEscrowDir() {
    const p = await pickFolder();
    if (p) {
      escrowDir = p;
      await refreshSameVolumeCheck(p);
    }
  }

  async function runEscrow() {
    const trimmedDir = escrowDir.trim();
    if (!trimmedDir || escrowBusy) return;
    // Defense-in-depth: never write recovery files while a same-volume check
    // for the current (escrowDir, folderPath) pair is still pending or
    // unacknowledged.
    if (requiresSameVolumeCheck && sameVolumePending) {
      const check = await refreshSameVolumeCheck(trimmedDir);
      if (wizardDisposed || !check) return;
    }
    if (sameVolumeRisk && !sameVolumeAcknowledged) return;

    escrowError = null;
    escrowBusy = true;
    escrowVerified = false;
    escrowResult = null;
    sheetConfirmed = false;
    sheetRemoved = false;
    usbRemoved = false;
    removeError = null;
    try {
      const res = await escrowInit(trimmedDir);
      // Keychain/escrow mutation has committed; refresh shared status even if
      // the wizard closes before verification finishes.
      void backupStatusStore.refresh();
      await escrowVerify(res.sheetPath);
      await escrowVerify(res.usbPath);
      if (wizardDisposed) return;
      escrowResult = res;
      if (res.recoveryDomain) {
        recoveryDomain = res.recoveryDomain;
      }
      alreadyEscrowed = true;
      escrowVerified = true;
    } catch (e) {
      if (!wizardDisposed) {
        escrowResult = null;
        escrowVerified = false;
        escrowError = formatError(e) || 'Could not generate recovery files.';
      }
    } finally {
      if (!wizardDisposed) escrowBusy = false;
    }
  }

  function startEscrowFirstForAgent() {
    returnToAgentAfterEscrow = true;
    step = 'escrow';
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
        kind === 'agent' && agentToken.trim() ? agentToken.trim() : null,
        kind === 'folder' ? folderPath : null,
      );
      // Schedule/destination commit already landed — refresh shared stores
      // BEFORE checking disposal so closing Settings mid-save stays truthful.
      void backupStatusStore.refresh();
      const settingsReload = settings.load();
      if (wizardDisposed) {
        void settingsReload;
        return;
      }
      agentToken = '';
      if (kind === 'agent') {
        hasStoredToken = true;
        storedAgentUrl = trimmedUrl;
      } else if (kind === 'folder') {
        savedConfig = null;
        hasStoredToken = false;
        storedAgentUrl = '';
        storedQualificationConfigured = false;
        persistedFolderPath = folderPath;
      }
      scheduleInstalled = true;
      existingScheduleInstalled = true;
      manualOnlyChosen = false;
      await settingsReload;
    } catch (e) {
      if (!wizardDisposed) {
        scheduleError = formatError(e) || 'Could not install the backup schedule.';
      }
    } finally {
      if (!wizardDisposed) scheduleBusy = false;
    }
  }

  /** macOS "Manual backups only": persists the folder destination AND removes
   *  any existing launchd schedule (propagating unload/removal failures loudly
   *  instead of claiming manual-only success while a schedule still runs). */
  async function chooseManualOnly() {
    scheduleError = null;
    folderSaveError = null;
    scheduleBusy = true;
    let mutated = false;
    try {
      if (existingScheduleInstalled) {
        await uninstallBackupSchedule();
        mutated = true;
        if (wizardDisposed) return;
        existingScheduleInstalled = false;
        scheduleInstalled = false;
      }
      if (kind === 'folder' && folderPath && persistedFolderPath !== folderPath) {
        const committed = await backupConfigureFolder(folderPath);
        mutated = true;
        if (typeof settings.applyCommitted === 'function') {
          settings.applyCommitted(committed);
        } else {
          void settings.load();
        }
        if (wizardDisposed) return;
        persistedFolderPath = folderPath;
        savedConfig = null;
        hasStoredToken = false;
        storedAgentUrl = '';
        storedQualificationConfigured = false;
      }
      manualOnlyChosen = true;
    } catch (e) {
      if (!wizardDisposed) {
        manualOnlyChosen = false;
        scheduleError = formatError(e) || 'Could not switch to manual backups only.';
      }
    } finally {
      if (!wizardDisposed) scheduleBusy = false;
      if (mutated) void backupStatusStore.refresh();
    }
  }

  async function runFirstBackup() {
    if (jobRunning || wizardDisposed) return;
    jobLines = [];
    jobRunning = true;
    jobResult = null;
    jobError = null;
    refreshSeq++;
    statusRefresh = null;
    refreshError = null;
    detachBackupEventListener();
    let startedBackup = false;
    try {
      let unlisten: (() => void) | null = null;
      try {
        unlisten = await onBackupJobEvent((e) => {
          if (!wizardDisposed) jobLines.push(e);
        });
      } catch {
        // Non-fatal
      }
      if (wizardDisposed) {
        unlisten?.();
        return;
      }
      backupEventUnlisten = unlisten;
      startedBackup = true;
      const res = await runBackupNow();
      if (!wizardDisposed) jobResult = res;
    } catch (e) {
      if (!wizardDisposed) {
        jobError = formatError(e) || 'Backup job could not start.';
        jobResult = { outcome: 'failed', statusWriteFailed: false };
      }
    } finally {
      detachBackupEventListener();
      if (!wizardDisposed) jobRunning = false;
      if (startedBackup) void backupStatusStore.refresh();
    }
  }

  function show(path: string) {
    void revealItemInDir(path);
  }

  const escrowStepOk = $derived(
    (escrowVerified && sheetConfirmed) || (alreadyEscrowed && skipEscrow),
  );
  const scheduleStepOk = $derived(scheduleInstalled || manualOnlyChosen || !schedSupported);

  async function ensureNonMacFolderConfigured(): Promise<boolean> {
    if (schedSupported || kind !== 'folder' || !folderPath) return true;
    if (persistedFolderPath === folderPath) return true;
    folderSaveError = null;
    folderSaveBusy = true;
    try {
      const committed = await backupConfigureFolder(folderPath);
      if (typeof settings.applyCommitted === 'function') {
        settings.applyCommitted(committed);
      } else {
        void settings.load();
      }
      void backupStatusStore.refresh();
      if (!wizardDisposed) {
        persistedFolderPath = folderPath;
        savedConfig = null;
        hasStoredToken = false;
        storedAgentUrl = '';
        storedQualificationConfigured = false;
      }
      return true;
    } catch (e) {
      if (!wizardDisposed) {
        folderSaveError = formatError(e) || 'Could not save the backup folder.';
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
      if (requiresSameVolumeCheck && sameVolumeCheckedPair !== currentSameVolumePair) {
        void refreshSameVolumeCheck(escrowDir);
      }
    } else if (step === 'escrow' && escrowStepOk) {
      if (returnToAgentAfterEscrow) {
        returnToAgentAfterEscrow = false;
        step = 'destination';
      } else {
        step = 'schedule';
      }
    } else if (step === 'schedule' && scheduleStepOk) {
      if (!(await ensureNonMacFolderConfigured())) return;
      step = 'firstrun';
    }
  }
  function back() {
    if (step === 'escrow') {
      returnToAgentAfterEscrow = false;
      step = 'destination';
    } else if (step === 'schedule') step = 'escrow';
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
      Backups are encrypted with zero patient-identifying filenames, so an external drive or a
      cloud-synced folder is safe to use.
    </p>
    <div class="cards">
      <button
        type="button"
        class="card"
        class:selected={kind === 'folder' && folderSubtype === 'usb'}
        onclick={() => void chooseFolderDest('usb')}
        data-testid="card-usb"
      >
        <strong>USB or external drive</strong>
        <span>Recommended: plug in a drive and pick it. Unplug it between backups for strong ransomware protection.</span>
        {#if kind === 'folder' && folderSubtype === 'usb' && folderPath}
          <code>{folderPath}</code>
        {/if}
      </button>
      <button
        type="button"
        class="card"
        class:selected={kind === 'folder' && folderSubtype === 'local-folder'}
        onclick={() => void chooseFolderDest('local-folder')}
        data-testid="card-local-folder"
      >
        <strong>Folder on this computer or cloud drive</strong>
        <span>Pick a folder synced to iCloud Drive, OneDrive, Dropbox, or a network share.</span>
        {#if kind === 'folder' && folderSubtype === 'local-folder' && folderPath}
          <code>{folderPath}</code>
        {/if}
      </button>
      <button
        type="button"
        class="card secondary-card"
        class:selected={kind === 'agent'}
        onclick={() => {
          folderProbeSeq++;
          probing = false;
          kind = 'agent';
          folderSubtype = null;
        }}
        data-testid="card-agent"
      >
        <strong>Backup server (Clinic IT setup)</strong>
        <span>
          An append-only backup server managed by clinic IT (separate from FerriScribe's Office
          Server).
        </span>
      </button>
    </div>

    {#if probing}<p class="hint">Checking the folder…</p>{/if}
    {#if probe && kind === 'folder'}
      {#if probe.writable}
        <p class="ok" data-testid="folder-probe-ok">
          ✓ FerriScribe can write here{probe.freeBytes != null
            ? ` · ${formatBytesHuman(probe.freeBytes)} free`
            : ''}{probe.estimatedBackupBytes != null
            ? ` (estimated backup size: ~${formatBytesHuman(probe.estimatedBackupBytes)})`
            : ''}
        </p>
        {#if tightSpaceWarning}
          <p class="warn-note" role="status" data-testid="low-space-warning">
            ⚠ Free space looks tight compared to your current recordings. Consider a larger drive.
          </p>
        {/if}
        {#if probe.isRemovableVolume === false}
          <p class="warn-note" role="status" data-testid="internal-drive-warning">
            ⚠ This folder looks like it's on this computer's internal drive. Unless it syncs to
            cloud storage, a hardware failure or theft would lose both live notes and backups.
          </p>
        {/if}
      {:else}
        <p class="err" role="alert" data-testid="folder-probe-error">
          ✗ {probe.problem ?? 'Folder is not usable.'}
        </p>
      {/if}
    {/if}
    {#if folderSaveError && kind === 'folder'}
      <p class="err" role="alert" data-testid="folder-save-error">{folderSaveError}</p>
    {/if}

    {#if kind === 'agent'}
      <div class="form-group">
        {#if !alreadyEscrowed && !escrowResult}
          <div class="escrow-first-banner" data-testid="agent-escrow-first">
            <p class="hint">
              <strong>Need your clinic trust export?</strong> Generate your Recovery Key first so
              FerriScribe can show your machine's Recovery Domain ID for clinic IT.
            </p>
            <button
              type="button"
              class="btn-secondary"
              onclick={startEscrowFirstForAgent}
              data-testid="agent-create-key-first"
            >
              Generate Recovery Key first
            </button>
          </div>
        {:else if recoveryDomain}
          <div class="domain-box" data-testid="recovery-domain-display">
            <span class="hint">Recovery Domain ID (share with clinic IT for trust export):</span>
            <div class="domain-row">
              <code>{recoveryDomain}</code>
              <button type="button" class="link-btn" onclick={() => void copyRecoveryDomain()}>
                {copiedDomain ? 'Copied' : 'Copy'}
              </button>
            </div>
          </div>
        {/if}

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
          placeholder={hasStoredToken && agentMatchesStored
            ? 'leave blank to keep stored token, or paste new token to rotate'
            : 'paste token'}
          autocomplete="off"
        />
        <div class="trust-header">
          <label for="wiz-trust" class="form-label">
            Admin trust export (nonsecret qualification JSON)
          </label>
          <input
            bind:this={trustFileInput}
            type="file"
            accept=".json,application/json"
            class="sr-file-input"
            onchange={handleTrustFileChange}
            data-testid="trust-json-file-input"
          />
          <button
            type="button"
            class="link-btn"
            onclick={() => trustFileInput?.click()}
            data-testid="load-trust-json-btn"
          >
            Load .json file
          </button>
        </div>
        <textarea
          id="wiz-trust"
          class="text-input"
          rows="4"
          bind:value={trustExport}
          oninput={invalidateAgentEdit}
          placeholder={storedQualificationConfigured && agentMatchesStored
            ? 'Already imported for this server — leave blank to keep when rotating token, or paste new JSON to update'
            : 'Paste the admin trust export JSON here (or click Load .json file)'}
          spellcheck="false"
        ></textarea>
        <p class="hint">
          Provided by whoever operates the backup server. Nonsecret: it names the target's identity
          and verifier epoch — it never contains a verifier or admin token.
        </p>
        <div class="agent-actions">
          <button type="button" class="btn-secondary" onclick={testAgent} disabled={agentTesting}>
            {agentTesting ? 'Testing…' : 'Test connection'}
          </button>
          <button
            type="button"
            class="btn-secondary"
            onclick={saveTargetConfig}
            disabled={!canSaveTargetConfig}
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
                  : ''}.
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
      This sheet is the only thing that can unlock your backups on a new computer. Print it and keep
      it somewhere safe away from this computer (such as a locked cabinet or fire-safe).
    </p>
    {#if alreadyEscrowed && !escrowResult}
      <p class="ok">✓ A recovery key is already set up on this computer.</p>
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
        <button type="button" class="btn-secondary" onclick={chooseEscrowDir}>
          {escrowDir ? 'Change folder…' : 'Choose where to save the recovery files…'}
        </button>
        {#if escrowDir}<code>{escrowDir}</code>{/if}

        {#if sameVolumeChecking}
          <p class="hint" role="status" data-testid="same-volume-checking">
            Checking whether this folder is on the same drive as your backups…
          </p>
        {:else if sameVolumeRisk}
          <div class="warn-box" role="alert" data-testid="same-volume-warning">
            <p>
              <strong>⚠ Same drive as your backups:</strong> Storing your recovery key on the same
              drive as your backups means anyone who finds that drive could unlock your clinical
              notes. Pick a different location (like your Desktop to print, then delete the file).
            </p>
            <label class="confirm">
              <input
                type="checkbox"
                bind:checked={sameVolumeAcknowledged}
                data-testid="same-volume-ack"
              />
              I understand — I will print or move the key off this drive right away
            </label>
          </div>
        {:else if sameVolumeUnknown}
          <p class="warn-note" role="status" data-testid="same-volume-unknown">
            ⚠ FerriScribe couldn't confirm whether this folder is on a separate drive. Make sure your
            printed recovery key is stored separately from your backup drive.
          </p>
        {/if}

        <button
          type="button"
          class="btn-primary"
          onclick={runEscrow}
          disabled={!escrowDir.trim() ||
            escrowBusy ||
            sameVolumePending ||
            (sameVolumeRisk && !sameVolumeAcknowledged)}
        >
          {escrowBusy ? 'Writing…' : 'Generate recovery files'}
        </button>
      </div>
    {:else if escrowResult}
      {#if escrowVerified}
        <p class="ok" role="status">✓ Recovery files written and verified.</p>
      {/if}
      <div class="print-actions">
        <button
          type="button"
          class="btn-primary"
          onclick={() => void handlePrintRecoverySheet()}
          disabled={printBusy}
          data-testid="print-recovery-sheet-btn"
        >
          {printBusy ? 'Preparing print…' : 'Print recovery sheet'}
        </button>
        {#if printSheetText !== null}
          <button
            type="button"
            class="btn-secondary"
            onclick={() => {
              printSeq++;
              clearPrintSheet();
            }}
            data-testid="done-printing-btn"
          >
            Done printing
          </button>
        {/if}
      </div>
      {#if printError}
        <p class="err" role="alert" data-testid="print-error">{printError}</p>
      {/if}
      <p class="hint">
        Your OS print spooler may briefly cache print jobs; FerriScribe clears the printable sheet
        from app memory immediately after printing.
      </p>
      <ul class="artifact-list">
        <li>
          <code>{escrowResult.sheetPath}</code> — printable recovery sheet
          {#if sheetRemoved}
            <span class="ok">(removed locally)</span>
          {:else}
            <button
              type="button"
              class="link-btn"
              onclick={() => show(escrowResult!.sheetPath)}
            >
              Open saved file in {fileManagerLabel}
            </button>
          {/if}
        </li>
        <li>
          <code>{escrowResult.usbPath}</code> — copy to a separate offline USB stick first (recommended)
          {#if usbRemoved}
            <span class="ok">(removed locally)</span>
          {:else}
            <button type="button" class="link-btn" onclick={() => show(escrowResult!.usbPath)}>
              show in {fileManagerLabel}
            </button>
          {/if}
        </li>
      </ul>
      <p class="hint">
        Tip: Copy the <code>.escrow</code> file to a separate offline USB drive (not your backup
        drive) and print the recovery sheet, then remove the local copies below if this folder syncs
        to cloud storage.
      </p>
      <label class="confirm">
        <input type="checkbox" bind:checked={sheetConfirmed} />
        I've printed the sheet and put it somewhere safe away from this computer.
      </label>

      {#if sheetRemoved && usbRemoved}
        <p class="ok" role="status" data-testid="escrow-removed-ok">
          ✓ Local recovery files removed from this folder. If this folder syncs to iCloud Drive,
          OneDrive, or Time Machine, also clear its trash or version history.
        </p>
      {:else}
        <div class="cleanup-row">
          <button
            type="button"
            class="btn-secondary"
            onclick={() => void handleRemoveLocalEscrowFiles()}
            disabled={!sheetConfirmed || removeBusy}
            data-testid="remove-local-escrow-btn"
          >
            {removeBusy
              ? 'Removing local files…'
              : "I've printed / moved my copies — remove local files from this folder"}
          </button>
          {#if removeError}
            <p class="err" role="alert" data-testid="remove-escrow-error">{removeError}</p>
          {/if}
        </div>
      {/if}

      {#if printSheetText !== null}
        <div class="recovery-print-sheet" data-testid="recovery-print-sheet" use:portalToBody>
          <pre>{printSheetText}</pre>
        </div>
      {/if}
    {/if}
    {#if escrowError}
      <p class="err" role="alert" data-testid="escrow-error">{escrowError}</p>
    {/if}
  {:else if step === 'schedule'}
    <h4>When should backups run?</h4>
    {#if schedSupported}
      <p class="hint">
        Automatic daily backups run even when FerriScribe is closed. Or choose manual backups if you
        prefer plugging in your USB drive yourself and clicking Back up now.
      </p>
      <div class="form-group">
        <label for="wiz-time" class="form-label">Daily backup time</label>
        <input id="wiz-time" class="text-input time" type="time" bind:value={time} />
        <div class="schedule-actions">
          <button
            type="button"
            class="btn-primary"
            onclick={installSchedule}
            disabled={scheduleBusy}
          >
            {scheduleBusy
              ? 'Saving…'
              : scheduleInstalled
                ? 'Update daily time'
                : 'Turn on daily backups'}
          </button>
          <button
            type="button"
            class="btn-secondary"
            onclick={() => void chooseManualOnly()}
            disabled={scheduleBusy}
            data-testid="manual-only-btn"
          >
            Manual backups only
          </button>
        </div>
        {#if scheduleInstalled}
          <p class="ok" role="status">✓ Daily backups scheduled.</p>
        {:else if manualOnlyChosen}
          <p class="ok" role="status" data-testid="manual-only-confirmed">
            ✓ Saved for manual backups only (click Back up now anytime in Settings → Backup).
          </p>
        {/if}
        {#if scheduleError}
          <p class="err" role="alert" data-testid="schedule-error">{scheduleError}</p>
        {/if}
      </div>
    {:else}
      <p class="hint" data-testid="non-mac-schedule-note">
        Automatic background scheduling is macOS-only right now. Your encrypted backup is ready to
        use manually — run "Back up now" on the next step and anytime from Settings → Backup.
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
    <h4>First backup {kind === 'agent' ? 'upload' : '+ safety check'}</h4>
    <p class="hint">
      {#if kind === 'agent'}
        Uploads your first encrypted backup to the backup server. The server's independent verifier
        will confirm it after upload.
      {:else}
        Runs your first encrypted backup now and automatically verifies that it can be restored.
      {/if}
    </p>
    <button type="button" class="btn-primary" onclick={runFirstBackup} disabled={jobRunning}>
      {jobRunning ? 'Running…' : 'Back up now'}
    </button>
    {#if jobRunning || jobLines.length > 0}
      <div class="phase-stepper" aria-live="polite" data-testid="wizard-phase-stepper">
        {#each wizardJobSteps as s (s.id)}
          <div class="phase-step {s.state}">
            <span class="phase-icon" aria-hidden="true">
              {s.state === 'done' ? '✓' : s.state === 'fail' ? '✗' : s.state === 'active' ? '●' : '○'}
            </span>
            <span>{s.label}</span>
          </div>
        {/each}
      </div>
    {/if}
    {#if jobLines.length > 0}
      <details class="job-log-details" data-testid="wizard-job-log-details">
        <summary>Show technical log ({jobLines.length})</summary>
        <div class="job-log" aria-live="polite">
          {#each jobLines as line, i (i)}
            <div class="job-line {line.kind}">
              {line.kind === 'ok' ? '✓' : line.kind === 'fail' ? '✗' : '·'} {line.line}
            </div>
          {/each}
        </div>
      </details>
    {/if}
    {#if jobResult?.outcome === 'verified' && !jobResult.statusWriteFailed}
      <p class="ok" role="status" data-testid="verified-message">
        ✓ Your data is backed up and a test restore passed.
      </p>
    {:else if jobResult?.outcome === 'awaitingVerification' && !jobResult.statusWriteFailed}
      <p class="pending" role="status" data-testid="queued-message">
        Upload queued — the backup server's independent verifier will confirm it. Not verified yet;
        check Settings → Backup after the verifier runs.
      </p>
    {:else if jobResult?.outcome === 'skipped'}
      <p class="err" role="alert" data-testid="skipped-message">
        ⏳ Another backup was already running — this one was skipped. Try again shortly.
      </p>
    {:else if jobResult}
      {#if jobResult.statusWriteFailed}
        <p class="err" role="alert" data-testid="status-write-failed">
          ⚠ The backup ran, but saving its status FAILED — this screen cannot confirm the run was
          recorded. Refresh reads the saved state; run the backup again to replace the uncertain
          attempt.
        </p>
        <div class="swf-recovery">
          <button
            type="button"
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
              {statusRefresh.fresh ? '(verified for recovery)' : '(not verified for recovery yet)'}
            </p>
          {/if}
          {#if refreshError}
            <p class="err" role="alert" data-testid="refresh-error">
              Couldn't read the saved status: {refreshError} — try Refresh again, or run the backup
              again.
            </p>
          {/if}
          <p class="hint">
            Refreshing cannot repair the failed status write — only a new backup run records a fresh
            result.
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
        type="button"
        class="btn-secondary"
        onclick={back}
        disabled={jobRunning || scheduleBusy || escrowBusy || folderSaveBusy || savingConfig}
      >
        Back
      </button>
    {/if}
    {#if step === 'firstrun' && jobResult !== null && !jobResult.statusWriteFailed && (jobResult.outcome === 'verified' || jobResult.outcome === 'awaitingVerification')}
      <button type="button" class="btn-primary" onclick={() => onDone?.()} disabled={doneDisabled}>
        {doneDisabled ? 'Finishing…' : 'Done'}
      </button>
    {:else if step !== 'firstrun'}
      <button
        type="button"
        class="btn-primary"
        onclick={() => void next()}
        disabled={folderSaveBusy ||
          (step === 'destination' && !destOk) ||
          (step === 'escrow' && !escrowStepOk) ||
          (step === 'schedule' && !scheduleStepOk)}
      >
        {folderSaveBusy
          ? 'Saving…'
          : step === 'escrow' && returnToAgentAfterEscrow
            ? 'Back to Backup Server'
            : 'Continue'}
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
    color: var(--text-secondary);
    margin-left: 6px;
  }
  h4 {
    margin: 0;
    font-size: 15px;
  }
  .hint {
    font-size: 12px;
    color: var(--text-secondary);
    margin: 0;
    line-height: 1.5;
  }
  .cards {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .card {
    text-align: left;
    padding: 10px 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    background: var(--bg-secondary);
    color: var(--text-primary);
    cursor: pointer;
    display: flex;
    flex-direction: column;
    gap: 4px;
  }
  .card.secondary-card {
    background: transparent;
  }
  .card.selected {
    border-color: var(--accent);
    box-shadow: 0 0 0 1px var(--accent);
  }
  .card span {
    font-size: 12px;
    color: var(--text-secondary);
  }
  .card code {
    font-size: 11px;
    color: var(--text-primary);
    overflow-wrap: anywhere;
  }
  .form-group {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .form-label {
    font-size: 12px;
    font-weight: 500;
    color: var(--text-primary);
  }
  .trust-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }
  .sr-file-input {
    display: none;
  }
  .text-input {
    padding: 7px 10px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--bg-primary);
    color: var(--text-primary);
    font-size: 13px;
  }
  .text-input.time {
    width: 140px;
  }
  .agent-actions,
  .schedule-actions {
    display: flex;
    gap: 8px;
    flex-wrap: wrap;
  }
  .escrow-first-banner,
  .domain-box,
  .warn-box {
    padding: 10px 12px;
    border-radius: var(--radius-sm);
    border: 1px solid var(--border);
    background: var(--bg-secondary);
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .warn-box {
    border-color: color-mix(in srgb, var(--warning, #d97706) 50%, transparent);
    background: color-mix(in srgb, var(--warning, #d97706) 10%, transparent);
    font-size: 12.5px;
  }
  .warn-box p {
    margin: 0;
  }
  .domain-row {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }
  .domain-row code {
    font-size: 11px;
    overflow-wrap: anywhere;
  }
  .ok {
    color: var(--success-text);
    font-size: 12.5px;
    margin: 0;
  }
  .warn-note {
    color: var(--warning-text, #d97706);
    font-size: 12.5px;
    margin: 0;
  }
  .pending {
    color: var(--text-primary);
    font-size: 12.5px;
    margin: 0;
  }
  .err {
    color: var(--danger-text);
    font-size: 12.5px;
    margin: 0;
  }
  .artifact-list {
    margin: 0;
    padding-left: 18px;
    font-size: 12px;
    color: var(--text-secondary);
  }
  .artifact-list li {
    margin-bottom: 4px;
    overflow-wrap: anywhere;
  }
  .link-btn {
    background: transparent;
    border: none;
    color: var(--accent);
    cursor: pointer;
    font-size: 12px;
    text-decoration: underline;
    padding: 0 4px;
  }
  .confirm {
    display: flex;
    align-items: flex-start;
    gap: 8px;
    font-size: 12.5px;
    color: var(--text-primary);
    cursor: pointer;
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
  .job-line.step {
    color: var(--text-primary);
  }
  .swf-recovery {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .nav {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
    margin-top: 6px;
  }
  .btn-primary {
    padding: 8px 16px;
    background: var(--accent);
    color: var(--bg-primary);
    border: 1px solid var(--accent);
    border-radius: var(--radius-md);
    cursor: pointer;
    font-weight: 500;
  }
  .btn-secondary {
    padding: 8px 16px;
    background: transparent;
    color: var(--text-primary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    cursor: pointer;
  }
  button:disabled {
    opacity: 0.5;
    cursor: default;
  }
  .print-actions,
  .cleanup-row {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 6px;
  }
  .print-actions {
    flex-direction: row;
    flex-wrap: wrap;
    align-items: center;
  }
  .recovery-print-sheet {
    display: none;
  }
  .phase-stepper {
    display: flex;
    flex-direction: column;
    gap: 5px;
    padding: 10px 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--bg-secondary);
    font-size: 12.5px;
  }
  .phase-step {
    display: flex;
    align-items: center;
    gap: 8px;
    color: var(--text-muted);
  }
  .phase-step.active {
    color: var(--text-primary);
    font-weight: 500;
  }
  .phase-step.done {
    color: var(--success-text);
  }
  .phase-step.fail {
    color: var(--danger-text);
    font-weight: 500;
  }
  .phase-icon {
    width: 14px;
    text-align: center;
    flex-shrink: 0;
  }
  .job-log-details {
    font-size: 12px;
  }
  .job-log-details summary {
    cursor: pointer;
    color: var(--text-secondary);
    font-weight: 500;
    user-select: none;
    margin-bottom: 4px;
  }
</style>
