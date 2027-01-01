import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';

export type LiveDataState =
  | 'empty'
  | 'empty_with_residual_key'
  | 'fresh_zero_notes'
  | 'has_existing_data'
  | 'locked_or_unreadable';

export interface RestoreSnapshotSummary {
  snapshotId: string;
  createdAt: string;
  recordingCount: number;
  audioFileCount: number;
  audioFreeCount: number;
  totalBytes: number;
  qualification: string;
}

export interface UnreadableSnapshotSummary {
  snapshotId: string;
  createdAt?: string | null;
  reason: string;
}

export interface RestoreInspection {
  sessionId: string;
  sourceKind: 'folderStore' | 'snapshotDir' | 'server';
  snapshots: RestoreSnapshotSummary[];
  skippedSnapshots?: UnreadableSnapshotSummary[];
  liveDataState: LiveDataState;
  existingRecordingCount: number | null;
}

export interface RestoreExecuteResult {
  snapshotId: string;
  filesRestored: number;
  recordingFiles: number;
  qualification: string;
  keystoreSkipped?: boolean;
  storagePathReset?: boolean;
}

export interface RestoreProgressEvent {
  phase: 'preparing' | 'verifying' | 'restoring' | 'done';
  message: string;
}

export async function getRestoreModeState(): Promise<boolean> {
  return invoke<boolean>('get_restore_mode_state');
}

export async function enterRestoreMode(): Promise<void> {
  return invoke<void>('enter_restore_mode');
}

export async function inspectFolderRestore(params: {
  sourcePath: string;
  keyFilePath?: string | null;
  keyHex?: string | null;
  checkCode?: string | null;
}): Promise<RestoreInspection> {
  return invoke<RestoreInspection>('backup_restore_inspect_folder', {
    sourcePath: params.sourcePath,
    keyFilePath: params.keyFilePath ?? null,
    keyHex: params.keyHex ?? null,
    checkCode: params.checkCode ?? null,
  });
}

export async function inspectServerRestore(params: {
  url: string;
  token: string;
  qualificationJson?: string | null;
  caPem?: string | null;
  keyFilePath?: string | null;
  keyHex?: string | null;
  checkCode?: string | null;
}): Promise<RestoreInspection> {
  return invoke<RestoreInspection>('backup_restore_inspect_server', {
    url: params.url,
    token: params.token,
    qualificationJson: params.qualificationJson ?? null,
    caPem: params.caPem ?? null,
    keyFilePath: params.keyFilePath ?? null,
    keyHex: params.keyHex ?? null,
    checkCode: params.checkCode ?? null,
  });
}

export async function cancelRestoreSession(sessionId: string): Promise<void> {
  return invoke<void>('backup_restore_cancel', { sessionId });
}

export async function executeRestore(params: {
  sessionId: string;
  snapshotId: string;
  confirmReplaceExisting: boolean;
}): Promise<RestoreExecuteResult> {
  return invoke<RestoreExecuteResult>('backup_restore_execute', {
    sessionId: params.sessionId,
    snapshotId: params.snapshotId,
    confirmReplaceExisting: params.confirmReplaceExisting,
  });
}

export async function onRestoreProgress(
  handler: (event: RestoreProgressEvent) => void,
): Promise<UnlistenFn> {
  return listen<RestoreProgressEvent>('restore-progress', (e) => handler(e.payload));
}

export async function onRecoveryExitBlocked(
  handler: (message: string) => void,
): Promise<UnlistenFn> {
  return listen<string>('recovery-exit-blocked', (e) => handler(e.payload));
}

export async function onRestoreModeRequested(handler: () => void): Promise<UnlistenFn> {
  return listen('restore-mode-requested', () => handler());
}
