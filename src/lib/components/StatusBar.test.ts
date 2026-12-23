// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen } from '@testing-library/svelte';
import StatusBar from './StatusBar.svelte';
import { backupStatusStore } from '../stores/backupStatus.svelte';
import { settingsNav } from '../stores/settingsNav.svelte';
import { translation } from '../stores/translation.svelte';
import type { BackupStatus } from '../api/backup';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn().mockResolvedValue(null),
}));

function folderStatus(over: Partial<BackupStatus> = {}): BackupStatus {
  const nowIso = new Date().toISOString();
  return {
    everRan: true,
    lastRunAt: nowIso,
    snapshotId: 'snap-1',
    drillPassed: true,
    stale: false,
    failure: null,
    pushedTo: '/Volumes/ClinicUSB',
    wrappingKeyPresent: true,
    scheduleInstalled: true,
    toolCopyOk: true,
    scheduleSupported: true,
    destinationKind: 'folder',
    destinationPresent: true,
    destinationMissing: false,
    coverageQualification: 'DEVICE',
    retentionQualified: true,
    lastAttemptAt: nowIso,
    lastAttemptFailure: null,
    verifiedRecoveryPoint: {
      snapshotId: 'snap-1',
      verifiedAt: nowIso,
      scope: 'DEVICE',
      coverage: {
        scope: 'DEVICE',
        required: 2,
        captured: 2,
        excludedRemote: 0,
        pending: 0,
        missingRequired: 0,
        unknown: 0,
        audioFree: 0,
        pendingReservations: 0,
        recordingCount: 2,
      },
      envelopeSha256: 'a'.repeat(64),
      anchorGeneration: 1,
      destinationKind: 'folder',
      rootId: 'root-1',
      retentionQualified: true,
      commitSequence: 1,
      evidenceSha256: null,
    },
    retentionReason: null,
    lastAttemptOutcome: 'verified',
    remoteVerificationState: 'notApplicable',
    remoteCandidateState: null,
    sourceQualificationConfigured: false,
    hasAppendToken: false,
    destPath: '/Volumes/ClinicUSB',
    destDisplayName: 'ClinicUSB',
    targetUrl: null,
    scheduleHour: 2,
    scheduleMinute: 0,
    failureCode: null,
    recoveryDomain: null,
    ...over,
  };
}

afterEach(() => {
  cleanup();
  backupStatusStore.reset();
  settingsNav.clear();
  translation.destroy();
});

describe('StatusBar backup indicator pill', () => {
  it('hides pill when backups are unconfigured', () => {
    backupStatusStore.status = folderStatus({
      destinationKind: 'local-only',
      wrappingKeyPresent: false,
    });
    render(StatusBar, { props: { onopenSettings: () => {} } });
    expect(screen.queryByTestId('statusbar-backup-pill')).toBeNull();
  });

  it('shows warning pill when drive is unplugged and navigates to Backup Settings on click', async () => {
    backupStatusStore.status = folderStatus({
      destinationPresent: false,
      destinationMissing: false,
    });
    render(StatusBar, { props: { onopenSettings: () => {} } });
    const pill = screen.getByTestId('statusbar-backup-pill');
    expect(pill.textContent).toContain('Backup drive unplugged');
    await fireEvent.click(pill);
    expect(settingsNav.state.requestedSection).toBe('backup');
  });

  it('shows quiet Backed up pill when protected', () => {
    backupStatusStore.status = folderStatus();
    render(StatusBar, { props: { onopenSettings: () => {} } });
    const pill = screen.getByTestId('statusbar-backup-pill');
    expect(pill.textContent).toContain('Backed up');
  });
});

describe('StatusBar translation capture indicator', () => {
  it('shows active translation recording indicator and elapsed time when Translate tab is capturing', () => {
    translation.phase = 'recording';
    translation.elapsed = 14;
    render(StatusBar, { props: { onopenSettings: () => {} } });
    const status = screen.getByTestId('statusbar-translation-status');
    expect(status.textContent).toContain('TRANSLATE');
    expect(document.body.textContent).toContain('00:14');
  });

  it('shows transcribing and translating status while Translate tab is processing', () => {
    translation.phase = 'transcribing';
    render(StatusBar, { props: { onopenSettings: () => {} } });
    expect(screen.getByTestId('statusbar-translation-status').textContent).toContain('Transcribing');

    cleanup();
    translation.phase = 'translating';
    render(StatusBar, { props: { onopenSettings: () => {} } });
    expect(screen.getByTestId('statusbar-translation-status').textContent).toContain('Translating');
  });
});
