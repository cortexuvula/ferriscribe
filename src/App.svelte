<script lang="ts">
  import './app.css';
  import { editParticipant } from './lib/stores/editParticipant';
  import { onMount, onDestroy } from 'svelte';
  import { settings } from './lib/stores/settings.svelte';
  import { icd9 as icd9Store } from './lib/stores/icd9.svelte';
  import { theme } from './lib/stores/theme.svelte';
  import { generation } from './lib/stores/generation.svelte';
  import { providerBusy, type BusyKind } from './lib/stores/providerBusy.svelte';
  import type { GenerationProgressStats } from './lib/types';
  import { updater } from './lib/stores/updater.svelte';
  import { invoke } from '@tauri-apps/api/core';
  import { listen, type UnlistenFn } from '@tauri-apps/api/event';
  import { onOpenUrl } from '@tauri-apps/plugin-deep-link';

  import Sidebar from './lib/components/Sidebar.svelte';
  import StatusBar from './lib/components/StatusBar.svelte';
  import UpdateBanner from './lib/components/UpdateBanner.svelte';
  import BackupHealthBanner from './lib/components/BackupHealthBanner.svelte';
  import SettingsDialog from './lib/dialogs/SettingsDialog.svelte';
  import DatabaseRecoveryDialog, {
    type RecoveryKind,
  } from './lib/dialogs/DatabaseRecoveryDialog.svelte';
  import FatalErrorDialog from './lib/dialogs/FatalErrorDialog.svelte';
  import RestoreWizard from './lib/components/RestoreWizard.svelte';
  import {
    enterRestoreMode,
    getRestoreModeState,
    onRestoreModeRequested,
  } from './lib/api/restore';
  import { confirmDialog } from './lib/stores/confirm.svelte';
  import { formatError } from './lib/types/errors';
  import { backupStatusStore } from './lib/stores/backupStatus.svelte';
  import OnboardingWizard from './lib/components/OnboardingWizard.svelte';
  import TermsGate from './lib/components/TermsGate.svelte';
  import EndpointOfflineDialog from './lib/components/EndpointOfflineDialog.svelte';
  import { settingsNav } from './lib/stores/settingsNav.svelte';
  import type { ServiceKind } from './lib/api/invokeWithOfflineHandling';
  import { recordings, selectRecording, startBackgroundSync, stopBackgroundSync } from './lib/stores/recordings.svelte';
  import type { RecordingsRetentionUpdatedPayload } from './lib/api/recordings';
  import { pipeline } from './lib/stores/pipeline.svelte';
  import { audio } from './lib/stores/audio.svelte';
  import { translation } from './lib/stores/translation.svelte';
  import { toasts } from './lib/stores/toasts.svelte';
  import ToastContainer from './lib/components/ToastContainer.svelte';
  import ConfirmHost from './lib/components/ConfirmHost.svelte';
  import RsvpReader from './lib/components/RsvpReader.svelte';
  import RsvpSectionPicker from './lib/components/RsvpSectionPicker.svelte';
  import { rsvp } from './lib/stores/rsvp.svelte';
  import { letterWriter } from './lib/stores/letterWriter.svelte';
  import { getSpellchecker } from './lib/components/rich_editor/spellcheck/spellchecker';
  import { requestSpellcheckRescan } from './lib/components/rich_editor/spellcheck/spellcheck_extension';
  import { subscribeContentSync } from './lib/api/contentSync';
  import { subscribeUserDictionary } from './lib/api/userDictionary';
  import { userDictionary } from './lib/stores/userDictionary.svelte';
  import { sanitizedErr } from './lib/utils/sanitizedErr';
  import {
    captureRegionOcr,
    toastOcrFailure,
    toastOcrOutcome,
    type CaptureOcrOutcome,
  } from './lib/api/screenshotOcr';

  // Pages
  import RecordTab from './lib/pages/RecordTab.svelte';
  import RecordingsTab from './lib/pages/RecordingsTab.svelte';
  import GenerateTab from './lib/pages/GenerateTab.svelte';
  import LetterWriterTab from './lib/pages/LetterWriterTab.svelte';
  import ChatTab from './lib/pages/ChatTab.svelte';
  import TranslateTab from './lib/pages/TranslateTab.svelte';
  import EditorTab from './lib/pages/EditorTab.svelte';

  const RECORDING_BOUND_TABS = new Set([
    'generate',
    'transcript',
    'soap',
    'referral',
    'letter',
    'peer_discussion',
  ]);
  const EDITOR_TABS = new Set([
    'transcript',
    'soap',
    'referral',
    'letter',
    'peer_discussion',
  ]);

  let activeTab = $state('record');
  let settingsOpen = $state(false);
  const showSelectedRecordingBanner = $derived(
    recordings.selectedRecording !== null && RECORDING_BOUND_TABS.has(activeTab),
  );
  const isEditorTab = $derived(EDITOR_TABS.has(activeTab));
  const showEditParticipantError = $derived(
    !$editParticipant.ready && Boolean($editParticipant.failed),
  );
  const showAppEditParticipantMessage = $derived(
    Boolean($editParticipant.message) && !isEditorTab,
  );

  // Any settingsNav.navigateTo(...) request also OPENS the dialog —
  // callers (onboarding deep-link, backup banner) don't need prop plumbing.
  $effect(() => {
    if (settingsNav.state.requestedSection) settingsOpen = true;
  });
  let previousTab = $state('record');

  /** Shared helper: open Settings dialog and navigate to a specific pane. */
  function openSettingsTo(target: 'models' | 'audio') {
    settingsOpen = true;
    settingsNav.navigateTo(target);
  }

  /** Open Settings dialog and navigate to the pane relevant to the offline service. */
  function onEndpointOfflineOpenSettings(service: ServiceKind) {
    openSettingsTo(service === 'AiProvider' ? 'models' : 'audio');
  }

  /** Open Settings dialog and navigate to the pane indicated by the health pill. */
  function onEndpointHealthOpenSettings(target: 'models' | 'audio') {
    openSettingsTo(target);
  }

  // Maintenance Restore Mode shell state. When true, AppState was NOT
  // initialized and no AppOwner lease is held — render only RestoreWizard.
  let restoreMode = $state(false);
  let restoreModePromptOpen = false;

  // Database recovery dialog state. The backend always registers
  // `RecoveryState` (Some(reason) on recovery, None on normal boot), so we
  // query it on mount instead of subscribing to a timing-race event.
  let recoveryReason = $state<string | null>(null);
  let recoveryKind = $state<RecoveryKind>('missing_key');

  // Fatal init-error dialog state. The backend registers `FatalErrorState`
  // (Some(message) on a non-recovery init failure, None otherwise) so a
  // corrupted-DB / migration / I/O error surfaces a dialog instead of the old
  // `panic!` (which under `panic = "abort"` was a silent hard exit).
  let fatalError = $state<string | null>(null);

  // First-run gating derived from `settings.committedState` (never optimistic
  // `settings.state`). This keeps TermsGate and OnboardingWizard mounted until
  // persistence confirms, so "Saving…" renders and save errors stay visible
  // instead of unmounting and remounting fresh components on rollback.
  const committedConfig = $derived(settings.committedState);
  const onboardingComplete = $derived(committedConfig?.onboarding_completed ?? false);
  // Terms-of-service gate: null until the user accepts (once — new users
  // see it before onboarding; existing users see it once after the update
  // that introduced the field). Rendering order matters: terms first, then
  // onboarding, then the shell.
  const termsAccepted = $derived(committedConfig?.tos_accepted_at != null);
  // The store initializes with default config where onboarding_completed=false.
  // Before settings.load() resolves, that default would flash the onboarding
  // wizard at returning users. Gate the whole wizard-vs-shell branch on the
  // store having loaded the real config so nothing renders prematurely.
  const settingsLoaded = $derived(settings.loaded);
  // If settings.load() fails (backend IPC error, corrupted config), the store
  // sets loadError=true. We surface a retryable error screen instead of a
  // permanent blank — without this the user gets an unresponsive window.
  const settingsLoadError = $derived(settings.loadError);
  // True once settings loaded without error AND the user has accepted ToS.
  // The edit participant starts here (including during Onboarding / StepWelcome)
  // so coordinated transitions like Welcome → Restore Mode (`prepare_restart`)
  // have a ready frontend participant without starting background subsystems
  // (updater, sync, audio, pipeline, global shortcuts) before onboarding ends.
  const editParticipantAllowed = $derived(
    settingsLoaded && !settingsLoadError && termsAccepted,
  );
  // True only once settings loaded without error AND the user has accepted ToS
  // and finished onboarding. All runtime subsystems (auto-update check,
  // background sync, global shortcuts, event listeners) activate strictly
  // behind this gate.
  const appReady = $derived(
    settingsLoaded && !settingsLoadError && termsAccepted && onboardingComplete,
  );

  async function retrySettingsLoad() {
    await settings.load();
  }

  // Content-sync background timer: active strictly while ToS + onboarding
  // are complete and content sync is enabled. Deriving the boolean avoids
  // restarting the 5-minute interval on unrelated settings edits, and the
  // effect cleanup stops the timer when sync disables, appReady becomes
  // false (e.g. reopening Setup Wizard), or App unmounts.
  const bgSyncEnabled = $derived(appReady && settings.state.sync_content);
  $effect(() => {
    if (!bgSyncEnabled) return;
    startBackgroundSync();
    return () => stopBackgroundSync();
  });

  // Intercept settings tab — open modal instead of navigating
  $effect(() => {
    if (activeTab === 'settings') {
      settingsOpen = true;
      activeTab = previousTab;
    } else {
      previousTab = activeTab;
    }
  });

  // Keep theme in sync with the loaded settings state. Gated on
  // settings.loaded so pre-paint hydration (public/theme-init.js + cached
  // localStorage preference) isn't overwritten by defaults before IPC
  // resolves, and recovery/fatal boot screens preserve the user's theme.
  $effect(() => {
    if (settings.loaded) {
      theme.set(settings.state.theme);
    }
  });

  // Keep the spellchecker's bundled-medical-wordlist flag in sync with
  // settings once the app shell is active. Deriving the primitive avoids
  // triggering full-document spellcheck rescans on unrelated settings edits
  // (which replace `settings.state`).
  const medicalDictEnabled = $derived(appReady ? settings.state.medical_dict_enabled : null);
  let lastMedicalDictEnabled: boolean | null = null;
  $effect(() => {
    if (medicalDictEnabled === null) {
      lastMedicalDictEnabled = null;
      return;
    }
    const prev = lastMedicalDictEnabled;
    lastMedicalDictEnabled = medicalDictEnabled;
    getSpellchecker().setMedicalEnabled(medicalDictEnabled);
    // Only rescan when toggling an already-active setting (or when a
    // non-default `false` setting arrives on startup).
    if (prev !== null || !medicalDictEnabled) {
      requestSpellcheckRescan();
    }
  });

  const USER_DICT_SYNC_DEBOUNCE_MS = 300;
  let userDictSyncTimer: ReturnType<typeof setTimeout> | null = null;

  let progressUnlisten: UnlistenFn | null = null;
  let providerBusyUnlisten: UnlistenFn | null = null;
  let pipelineCompleteUnlisten: UnlistenFn | null = null;
  let pipelineFailedUnlisten: UnlistenFn | null = null;
  let contentChangedUnlisten: UnlistenFn | null = null;
  let recordingUpdatedUnlisten: UnlistenFn | null = null;
  let retentionUpdatedUnlisten: UnlistenFn | null = null;
  let syncCompleteUnlisten: UnlistenFn | null = null;
  let userDictChangedUnlisten: UnlistenFn | null = null;
  let screenshotOcrUnlisten: UnlistenFn | null = null;
  let restoreModeRequestedUnlisten: UnlistenFn | null = null;
  let deepLinkUnlisten: UnlistenFn | null = null;
  // Theme sync is handled reactively via $effect above.
  let onGlobalKeydown: ((e: KeyboardEvent) => void) | null = null;
  let runtimeActive = false;
  let editParticipantActive = false;
  let runtimeEpoch = 0;
  let destroyed = false;

  /** In-app screenshot-OCR trigger. Toasts the outcome; expected
   *  cancellations and empty extractions are notices, not errors. A capture
   *  already running (e.g. the global hotkey won the same keypress on a
   *  platform where it doesn't consume the event) is a quiet no-op. */
  async function triggerScreenshotOcr() {
    try {
      const outcome = await captureRegionOcr();
      toastOcrOutcome(outcome);
    } catch (err) {
      // invoke rejections carry the serialized AppError struct;
      // toastOcrFailure's formatError pulls out the human message.
      toastOcrFailure(err);
    }
  }

  async function navigateToSoap(tab: string, recordingId: string) {
    try {
      await selectRecording(recordingId);
      activeTab = tab;
    } catch (err) {
      toasts.error(`Could not open recording: ${sanitizedErr(err)}`);
    }
  }

  function stopAppRuntime() {
    runtimeActive = false;
    ++runtimeEpoch;
    if (onGlobalKeydown) {
      window.removeEventListener('keydown', onGlobalKeydown);
      onGlobalKeydown = null;
    }
    progressUnlisten?.();
    progressUnlisten = null;
    providerBusyUnlisten?.();
    providerBusyUnlisten = null;
    pipeline.destroy();
    pipelineCompleteUnlisten?.();
    pipelineCompleteUnlisten = null;
    pipelineFailedUnlisten?.();
    pipelineFailedUnlisten = null;
    contentChangedUnlisten?.();
    contentChangedUnlisten = null;
    recordingUpdatedUnlisten?.();
    recordingUpdatedUnlisten = null;
    retentionUpdatedUnlisten?.();
    retentionUpdatedUnlisten = null;
    syncCompleteUnlisten?.();
    syncCompleteUnlisten = null;
    userDictChangedUnlisten?.();
    userDictChangedUnlisten = null;
    if (userDictSyncTimer !== null) {
      clearTimeout(userDictSyncTimer);
      userDictSyncTimer = null;
    }
    screenshotOcrUnlisten?.();
    screenshotOcrUnlisten = null;
    restoreModeRequestedUnlisten?.();
    restoreModeRequestedUnlisten = null;
    updater.stopAutoCheck();
    backupStatusStore.stop();
    audio.destroy();
    translation.destroy();
  }

  async function startAppRuntime() {
    if (destroyed) return;
    stopAppRuntime();
    runtimeActive = true;
    const epoch = ++runtimeEpoch;
    const isStale = () => destroyed || epoch !== runtimeEpoch;

    // Load the BC MSP ICD-9 code set for post-generation validation of
    // SOAP-note codes. Non-blocking — chips render neutrally until it
    // resolves, then re-validate reactively via the store's $state.
    icd9Store.load();
    icd9Store.loadDescriptions();

    // Start the auto-update check (if the user has it enabled). Only runs after
    // ToS acceptance and onboarding completion (StepUpdates consent).
    updater.startAutoCheck();
    backupStatusStore.start();

    onGlobalKeydown = (e: KeyboardEvent) => {
      const cmdOrCtrl = e.metaKey || e.ctrlKey;
      // Screenshot-OCR in-app shortcut (Cmd/Ctrl+Alt+O). Keyed on e.code —
      // Option remaps e.key on macOS ("ø" on US layouts), so e.key never
      // matches.
      if (cmdOrCtrl && e.altKey && e.code === 'KeyO') {
        e.preventDefault();
        void triggerScreenshotOcr();
        return;
      }
      if (!(cmdOrCtrl && e.shiftKey && (e.key === 'r' || e.key === 'R'))) return;
      e.preventDefault();
      // Already open — don't stack another reader/picker on top.
      if (rsvp.state.reader.open || rsvp.state.picker.open) return;
      // Standalone Letter Writer tab: speed-read its output (or no-op if empty)
      // — never fall through to an unrelated selected recording's SOAP note.
      if (activeTab === 'letter_writer') {
        if (letterWriter.output.trim()) {
          rsvp.openGeneric(letterWriter.output, 'letter');
        }
        return;
      }
      const rec = recordings.selectedRecording;
      if (!rec) return;
      // Respect the active tab so editor users speed-read the doc they see.
      // Never fall through to SOAP when another editor tab's document is empty.
      if (activeTab === 'soap') {
        if (rec.soap_note) rsvp.openSoap(rec.soap_note);
        return;
      }
      if (activeTab === 'referral') {
        if (rec.referral) rsvp.openGeneric(rec.referral, 'referral');
        return;
      }
      if (activeTab === 'letter') {
        if (rec.letter) rsvp.openGeneric(rec.letter, 'letter');
        return;
      }
      if (activeTab === 'peer_discussion') {
        if (rec.peer_discussion) rsvp.openGeneric(rec.peer_discussion, 'letter');
        return;
      }
      if (activeTab === 'transcript') {
        // Spec: transcripts are excluded from RSVP.
        return;
      }
      if (rec.soap_note) {
        // Fallback for 'record' / 'generate' / other: prefer SOAP.
        rsvp.openSoap(rec.soap_note);
      }
    };
    window.addEventListener('keydown', onGlobalKeydown);

    const register = (
      promise: Promise<UnlistenFn>,
      assign: (unlisten: UnlistenFn) => void,
    ): Promise<void> =>
      promise.then((unlisten) => {
        if (isStale()) {
          unlisten();
        } else {
          assign(unlisten);
        }
      });

    const scheduleUserDictRefresh = () => {
      if (userDictSyncTimer !== null) clearTimeout(userDictSyncTimer);
      userDictSyncTimer = setTimeout(() => {
        userDictSyncTimer = null;
        if (isStale()) return;
        void userDictionary
          .refresh()
          .then(() => {
            if (isStale()) return;
            if (getSpellchecker().ready) {
              requestSpellcheckRescan();
            }
          })
          .catch((e) =>
            console.error('Failed to reload user dictionary after sync:', sanitizedErr(e)),
          );
      }, USER_DICT_SYNC_DEBOUNCE_MS);
    };

    // Register all independent event listeners and subsystem init concurrently
    // instead of chaining them in a startup waterfall.
    await Promise.allSettled([
      register(
        listen<{ provider: string; kind: BusyKind }>('ai-server-busy', (event) => {
          if (isStale()) return;
          providerBusy.recordBusy(event.payload.provider, event.payload.kind);
        }),
        (u) => {
          providerBusyUnlisten = u;
        },
      ),
      // Listen for generation progress events globally so state persists across tab switches.
      register(
        listen<{
          type?: string;
          doc_type?: string;
          status: string;
          recording_id: string;
          progress?: GenerationProgressStats;
          tokens_generated?: number;
          thinking_tokens?: number;
          elapsed_ms?: number;
        }>('generation-progress', (event) => {
          if (isStale()) return;
          const { status, recording_id, progress, tokens_generated, elapsed_ms } = event.payload;
          // Rust currently serializes doc_type as "type" and nests stats.
          const type = event.payload.doc_type ?? event.payload.type;
          const normalizedStatus = status.trim();
          const waiting = normalizedStatus.toLowerCase().startsWith('waiting');
          const waitingText = waiting
            ? normalizedStatus.charAt(0).toUpperCase() + normalizedStatus.slice(1)
            : null;
          const streaming = ['generating', 'streaming'].includes(normalizedStatus.toLowerCase());
          const liveStats = streaming
            ? progress ?? (tokens_generated && elapsed_ms && elapsed_ms > 0
              ? { tokens: tokens_generated, elapsed_ms, tokens_per_second: tokens_generated / (elapsed_ms / 1000) }
              : null)
            : null;

          // Route SOAP streaming progress to an active pipeline run for this recording
          // (pipeline.launch never sets generation.state.generating). Non-SOAP events
          // and unrelated recordings are ignored so standalone GenerateTab runs cannot
          // cross-contaminate pipeline state.
          if (pipeline.isActive(recording_id) && (type === 'soap' ||
            (!type && pipeline.state.active[recording_id]?.stage === 'generating_soap'))) {
            pipeline.setProgressStats(recording_id, liveStats);
            pipeline.setStatusText(recording_id, waitingText);
          }

          // Keep standalone GenerateTab routing strictly filtered by generatingRecordingId.
          if (generation.state.generating === null) return;
          if (recording_id !== generation.state.generatingRecordingId) return;
          const docType = type ?? generation.state.generating;
          const prettyType =
            docType === 'peer_discussion'
              ? 'Peer discussion'
              : docType.charAt(0).toUpperCase() + docType.slice(1);
          generation.setProgress(waitingText ?? `${prettyType}: ${status}`);
          generation.setProgressStats(liveStats);
        }),
        (u) => {
          progressUnlisten = u;
        },
      ),
      pipeline.init().then(() => {
        if (isStale()) pipeline.destroy();
      }),
      // Recover orphan recording state (e.g. after a webview reload left the
      // backend capture running while the frontend thinks it's idle).
      audio.rehydrate(),
      register(
        listen<{ recording_id: string; display_name: string }>('pipeline-complete', (event) => {
          const { recording_id, display_name } = event.payload;
          toasts.add({
            message: `SOAP note ready for ${display_name}`,
            type: 'success',
            recordingId: recording_id,
            displayName: display_name,
            autoDismiss: true,
          });
        }),
        (u) => {
          pipelineCompleteUnlisten = u;
        },
      ),
      register(
        listen<{ recording_id: string; stage: string; error?: string }>(
          'pipeline-progress',
          (event) => {
            if (event.payload.stage === 'failed') {
              toasts.add({
                message: `Processing failed: ${sanitizedErr(event.payload.error ?? '')}`,
                type: 'error',
                recordingId: event.payload.recording_id,
                autoDismiss: false,
              });
            }
          },
        ),
        (u) => {
          pipelineFailedUnlisten = u;
        },
      ),
      // Content sync event listeners — registered globally so they survive tab switches.
      register(
        listen('content-changed', () => {
          recordings.syncNow();
        }),
        (u) => {
          contentChangedUnlisten = u;
        },
      ),
      register(
        listen('recording-updated', (e) => {
          const payload = e.payload as { id: string };
          recordings.handleRemoteUpdate(payload.id);
        }),
        (u) => {
          recordingUpdatedUnlisten = u;
        },
      ),
      register(
        listen<RecordingsRetentionUpdatedPayload>('recordings-retention-updated', (e) => {
          recordings.handleRetentionUpdated(e.payload);
        }),
        (u) => {
          retentionUpdatedUnlisten = u;
        },
      ),
      register(
        listen('content-sync-complete', () => {
          recordings.lastSyncedAt = new Date();
        }),
        (u) => {
          syncCompleteUnlisten = u;
        },
      ),
      // User dictionary sync — debounce bursts of remote changes and refresh
      // the unified store without eagerly loading nspell before an editor mounts.
      register(
        listen('user-dictionary-changed', scheduleUserDictRefresh),
        (u) => {
          userDictChangedUnlisten = u;
        },
      ),
      // Screenshot-OCR results from HEADLESS triggers (global hotkey, CLI
      // delegation) arrive as events — payload carries status/counts/error only.
      register(
        listen<{ status: string; chars: number; error?: string }>('screenshot-ocr', (event) => {
          const { status, chars, error } = event.payload;
          if (status === 'failed') {
            toastOcrFailure(error ?? 'unknown error');
            return;
          }
          toastOcrOutcome({ status: status as CaptureOcrOutcome['status'], chars });
        }),
        (u) => {
          screenshotOcrUnlisten = u;
        },
      ),
      // Second-instance `--restore-mode` requests arrive as an event so the
      // running primary can confirm with the user and cleanly close active work
      // through `enter_restore_mode` / `prepare_restart`.
      register(
        onRestoreModeRequested(() => {
          if (restoreModePromptOpen || destroyed) return;
          restoreModePromptOpen = true;
          void (async () => {
            try {
              const ok = await confirmDialog({
                title: 'Restart into Restore Mode?',
                message:
                  'FerriScribe will save your state, close the live database, and restart into Restore Mode so you can restore from a backup. Any active recording must be stopped first.',
                confirmLabel: 'Enter Restore Mode',
              });
              if (!ok || destroyed) return;
              await enterRestoreMode();
            } catch (err) {
              if (!destroyed) {
                toasts.add({
                  message: formatError(err) || 'Could not enter Restore Mode.',
                  type: 'error',
                  autoDismiss: false,
                });
              }
            } finally {
              restoreModePromptOpen = false;
            }
          })();
        }),
        (u) => {
          restoreModeRequestedUnlisten = u;
        },
      ),
    ]);
    if (isStale()) return;

    // Start SSE subscriptions in parallel after their event listeners are registered.
    await Promise.allSettled([
      subscribeContentSync().catch((err) => {
        console.error('Failed to start content sync subscription:', sanitizedErr(err));
      }),
      subscribeUserDictionary().catch((err) => {
        console.error('Failed to start user dictionary sync subscription:', sanitizedErr(err));
      }),
    ]);
  }

  // Keep the local edit participant ready as soon as ToS is accepted (including
  // during Onboarding so StepWelcome → Restore Mode passes `prepare_restart`),
  // while keeping all background subsystems gated behind `appReady` below.
  $effect(() => {
    if (editParticipantAllowed) {
      if (!editParticipantActive && !destroyed) {
        editParticipantActive = true;
        void editParticipant.start().catch(() => {});
      }
    } else if (editParticipantActive) {
      editParticipantActive = false;
      editParticipant.stop();
    }
  });

  // Activate app-shell runtime strictly when settings loaded cleanly AND both
  // TermsGate and OnboardingWizard are committed complete. Re-runs automatically
  // if retrySettingsLoad() recovers or after onboarding finishes; tears down if
  // the user reopens the setup wizard from Settings.
  $effect(() => {
    if (appReady) {
      if (!runtimeActive) {
        void startAppRuntime();
      }
    } else {
      settingsOpen = false;
      if (runtimeActive) {
        stopAppRuntime();
      }
    }
  });

  onMount(async () => {
    // Query Maintenance Restore Mode first. When active, AppState was NOT
    // initialized and no AppOwner lease is held — render only RestoreWizard.
    try {
      const active = await getRestoreModeState();
      if (active === true) {
        restoreMode = true;
        return;
      }
    } catch {
      // Tolerate older mocks/hosts without get_restore_mode_state.
    }

    // Query recovery state first. If the backend signaled recovery is
    // needed, AppState was not registered, so further init calls would
    // fail. Render only the recovery dialog in that case.
    // Query typed recovery info first, falling back to legacy string command
    // so older mocks/callers remain compatible.
    try {
      const info = await invoke<{ kind: RecoveryKind; reason: string } | null>(
        'get_database_recovery_info',
      );
      if (info && typeof info.reason === 'string') {
        recoveryKind = info.kind ?? 'missing_key';
        recoveryReason = info.reason;
      } else {
        const legacy = await invoke<string | null>('get_database_recovery_state');
        if (legacy) {
          recoveryKind = 'missing_key';
          recoveryReason = legacy;
        }
      }
    } catch {
      try {
        const legacy = await invoke<string | null>('get_database_recovery_state');
        if (legacy) {
          recoveryKind = 'missing_key';
          recoveryReason = legacy;
        }
      } catch (e) {
        console.error('Failed to query recovery state:', e);
      }
    }
    if (recoveryReason) {
      return;
    }

    // Query fatal init-error state next. If set, render the fatal-error
    // dialog and stop — AppState was not registered.
    try {
      fatalError = await invoke<string | null>('get_fatal_error');
    } catch (e) {
      console.error('Failed to query fatal error state:', e);
    }
    if (fatalError) {
      return;
    }

    // Register deep-link handler for ferriscribe:// URLs so both Onboarding
    // (StepPair) and Settings (ClientPair) can receive pairing links once ToS
    // has been accepted.
    try {
      const unlisten = await onOpenUrl((urls) => {
        if (!termsAccepted) return;
        const url = urls[0];
        if (url?.startsWith('ferriscribe://pair?')) {
          window.dispatchEvent(new CustomEvent('ferriscribe-pair-url', { detail: url }));
        }
      });
      if (destroyed) {
        unlisten();
      } else {
        deepLinkUnlisten = unlisten;
      }
    } catch {
      // Plugin not available in dev/non-Tauri context; paste path still works.
    }

    await settings.load();
  });

  onDestroy(() => {
    destroyed = true;
    stopAppRuntime();
    if (editParticipantActive) {
      editParticipantActive = false;
      editParticipant.stop();
    }
    deepLinkUnlisten?.();
    deepLinkUnlisten = null;
  });
</script>

{#if restoreMode}
  <RestoreWizard mode="standalone" />
{:else if recoveryReason}
  <DatabaseRecoveryDialog reason={recoveryReason} kind={recoveryKind} />
{:else if fatalError}
  <FatalErrorDialog message={fatalError} />
{:else if settingsLoadError}
  <div class="settings-load-error">
    <div class="error-card">
      <div class="error-icon" aria-hidden="true">⚙️</div>
      <h1>Couldn't load your settings</h1>
      <p>
        FerriScribe couldn't read its configuration from disk. This can happen
        after a forced shutdown or a permissions change.
      </p>
      <p class="error-hint">
        Try again — if it keeps failing, restart FerriScribe. Your recordings
        are safe.
      </p>
      <button type="button" onclick={retrySettingsLoad}>Try again</button>
    </div>
  </div>
{:else if !settingsLoaded}
  <!-- Blank while the real settings haven't loaded yet. The store's default
       config has onboarding_completed=false; rendering on it before load()
       completes would flash the onboarding wizard at returning users. -->
{:else if !termsAccepted}
  <TermsGate />
{:else if !onboardingComplete}
  <OnboardingWizard />
{:else}
<div class="app-shell">
  <UpdateBanner />
  <BackupHealthBanner />
  <div class="app-shell-grid">
  <aside class="app-sidebar">
    <Sidebar bind:activeTab />
  </aside>

  <main class="app-content">
    {#if showAppEditParticipantMessage || showEditParticipantError}
      <div
        class="editor-status-banner"
        class:error={showEditParticipantError}
        role={showEditParticipantError ? 'alert' : 'status'}
      >
        {#if showAppEditParticipantMessage}
          <span class="editor-status-message">{$editParticipant.message}</span>
        {/if}
        {#if showEditParticipantError}
          <button
            type="button"
            class="editor-retry-btn"
            onclick={() => void editParticipant.start().catch(() => {})}
          >
            Retry editor initialization
          </button>
        {/if}
      </div>
    {/if}
    {#if showSelectedRecordingBanner && recordings.selectedRecording}
      <div class="selected-recording-banner">
        <span class="banner-icon">🎙</span>
        <span class="banner-name">{recordings.selectedRecording.patient_name || recordings.selectedRecording.filename}</span>
        <span class="banner-meta">{new Date(recordings.selectedRecording.created_at).toLocaleDateString()}</span>
      </div>
    {/if}
    {#if activeTab === 'record'}
      <RecordTab onopenSettings={onEndpointHealthOpenSettings} />
    {:else if activeTab === 'recordings'}
      <RecordingsTab />
    {:else if activeTab === 'generate'}
      <GenerateTab onNavigateRecordings={() => (activeTab = 'recordings')} />
    {:else if activeTab === 'letter_writer'}
      <LetterWriterTab />
    {:else if activeTab === 'chat'}
      <ChatTab />
    {:else if activeTab === 'translate'}
      <TranslateTab />
    {:else if activeTab === 'transcript'}
      <EditorTab tabId="transcript" />
    {:else if activeTab === 'soap'}
      <EditorTab tabId="soap" />
    {:else if activeTab === 'referral'}
      <EditorTab tabId="referral" />
    {:else if activeTab === 'letter'}
      <EditorTab tabId="letter" />
    {:else if activeTab === 'peer_discussion'}
      <EditorTab tabId="peer_discussion" />
    {/if}
  </main>

  <footer class="app-statusbar">
    <StatusBar onopenSettings={onEndpointHealthOpenSettings} />
  </footer>
  </div><!-- /.app-shell-grid -->
</div>

<SettingsDialog bind:open={settingsOpen} />

<RsvpSectionPicker />
<RsvpReader />

<EndpointOfflineDialog onopenSettings={onEndpointOfflineOpenSettings} />
{/if}

<ToastContainer onNavigate={navigateToSoap} />
<ConfirmHost />

<style>
  .app-shell {
    display: flex;
    flex-direction: column;
    height: 100vh;
    overflow: hidden;
  }

  .app-shell > :global(.update-banner) {
    flex-shrink: 0;
  }

  .app-shell-grid {
    display: grid;
    grid-template-columns: var(--sidebar-width) 1fr;
    grid-template-rows: 1fr var(--statusbar-height);
    flex: 1;
    overflow: hidden;
  }

  .app-sidebar {
    grid-column: 1;
    grid-row: 1;
    overflow: hidden;
  }

  .app-content {
    grid-column: 2;
    grid-row: 1;
    overflow: hidden;
    display: flex;
    flex-direction: column;
    background-color: var(--bg-primary);
  }

  .app-statusbar {
    grid-column: 1 / -1;
    grid-row: 2;
  }

  .editor-status-banner {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 8px 16px;
    background-color: var(--warning-bg);
    border-bottom: 1px solid color-mix(in srgb, var(--warning) 35%, transparent);
    color: var(--text-primary);
    font-size: 12px;
    line-height: 1.4;
    flex-shrink: 0;
  }

  .editor-status-banner.error {
    background-color: var(--danger-bg);
    border-bottom-color: color-mix(in srgb, var(--danger) 35%, transparent);
    color: var(--danger-text);
  }

  .editor-status-message {
    min-width: 0;
  }

  .editor-retry-btn {
    flex-shrink: 0;
    margin-left: auto;
    padding: 4px 10px;
    font-size: 12px;
    font-weight: 500;
    color: var(--text-primary);
    background-color: var(--bg-card);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    cursor: pointer;
    transition: background-color 0.15s ease;
  }

  .editor-retry-btn:hover {
    background-color: var(--bg-hover);
  }

  .editor-retry-btn:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }

  .selected-recording-banner {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 6px 16px;
    background-color: var(--bg-secondary);
    border-bottom: 1px solid var(--border);
    font-size: 12px;
    flex-shrink: 0;
  }

  .banner-icon {
    font-size: 14px;
  }

  .banner-name {
    font-weight: 600;
    color: var(--text-primary);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .banner-meta {
    color: var(--text-muted);
    margin-left: auto;
    flex-shrink: 0;
  }

  /* Settings-load failure screen. Shown when settings.load() rejects so the
     user sees a retryable error instead of a permanent blank window. Kept
     lightweight and dependency-free — if this screen itself broke, there's
     no fallback, so it uses only inline-friendly CSS vars. */
  .settings-load-error {
    position: fixed;
    inset: 0;
    display: flex;
    align-items: center;
    justify-content: center;
    background-color: var(--bg-primary);
    color: var(--text-primary);
    padding: 24px;
  }

  .settings-load-error .error-card {
    max-width: 420px;
    text-align: center;
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 8px;
  }

  .settings-load-error .error-icon {
    font-size: 48px;
    margin-bottom: 8px;
  }

  .settings-load-error h1 {
    font-size: 20px;
    font-weight: 600;
    margin: 0;
  }

  .settings-load-error p {
    font-size: 14px;
    line-height: 1.5;
    color: var(--text-secondary);
    margin: 0;
  }

  .settings-load-error .error-hint {
    font-size: 12px;
    color: var(--text-muted);
    margin-top: 4px;
  }

  .settings-load-error button {
    margin-top: 16px;
    padding: 10px 24px;
    font-size: 14px;
    font-weight: 500;
    color: var(--text-inverse);
    background-color: var(--accent-solid);
    border: none;
    border-radius: 6px;
    cursor: pointer;
    transition: background-color 0.15s ease;
  }

  .settings-load-error button:hover {
    background-color: var(--accent-solid-hover);
  }
</style>
