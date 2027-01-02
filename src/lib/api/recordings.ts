import { invoke } from '@tauri-apps/api/core';
import type { Recording, RecordingSummary, TrashedRecordingSummary } from '../types';

export async function listRecordings(limit = 50, offset = 0): Promise<RecordingSummary[]> {
  return invoke('list_recordings', { limit, offset });
}

export async function getRecording(id: string): Promise<Recording> {
  return invoke('get_recording', { id });
}

export async function searchRecordings(query: string, limit = 20): Promise<Recording[]> {
  return invoke('search_recordings', { query, limit });
}

/** All active recording creation instants, one per recording (duplicates
 *  retained — group them locally to get per-date counts). Timestamps ONLY:
 *  no names, filenames, paths, documents, or metadata ever travel in this
 *  payload. Throws rather than returning a silently empty calendar when a
 *  stored timestamp is unreadable. */
export async function listRecordingCreationTimes(): Promise<string[]> {
  return invoke('list_recording_creation_times');
}

/** Options for queryRecordings — the composite Active-list query. All
 *  fields optional. `startIso`/`endIso` form a half-open [start, end)
 *  creation window and must be passed TOGETHER (an incomplete pair is
 *  rejected by the backend — never silently unfiltered). `search` is
 *  literal-term FTS (hyphens/quotes safe); empty string means no filter.
 *  `limit` defaults to 50 and caps at 200. */
export interface QueryRecordingsOptions {
  search?: string;
  startIso?: string;
  endIso?: string;
  limit?: number;
  offset?: number;
}

/** Composite Active-list query: optional search + optional creation-date
 *  window + paging, all intersected in SQL before LIMIT. Deterministic
 *  newest-first ordering (id tie-break) — the same order with or without
 *  search. Returns summary flags only, never transcript/SOAP documents. */
export async function queryRecordings(
  options: QueryRecordingsOptions = {},
): Promise<RecordingSummary[]> {
  return invoke('query_recordings', {
    search: options.search ?? null,
    startIso: options.startIso ?? null,
    endIso: options.endIso ?? null,
    limit: options.limit ?? 50,
    offset: options.offset ?? 0,
  });
}

export async function deleteRecording(id: string): Promise<void> {
  return invoke('delete_recording', { id });
}

export async function restoreRecording(id: string): Promise<void> {
  return invoke('restore_recording', { id });
}

/** Result of any bulk restore path: the ACTUAL count restored (may be lower
 *  than a preview when a purge or concurrent restore intervened). */
export interface RestoreResult {
  count: number;
  ids: string[];
}

/** Restore recordings by exact id set — the batch Undo for Move-all-to-Trash. */
export async function restoreRecordings(ids: string[]): Promise<RestoreResult> {
  return invoke('restore_recordings', { ids });
}

/** Result of "Move all to Trash": the count plus the exact id set trashed.
 *  The Undo toast restores exactly these ids — never "everything deleted
 *  since T", which could sweep in a later, unrelated deletion. */
export interface DeleteAllResult {
  count: number;
  ids: string[];
}

export async function deleteAllRecordings(): Promise<DeleteAllResult> {
  return invoke('delete_all_recordings');
}

/** Authoritative count of active (non-trashed) recordings. The recordings
 *  list is a paginated subset — dialogs promising "all N recordings" must
 *  use this number, never `list.length`. */
export async function countRecordings(): Promise<number> {
  return invoke('count_recordings');
}

/** Preview the same local-clock/encryption-guarded set the purge sweeper uses. */
export async function countSoftDeletedOlderThan(days: number): Promise<number> {
  return invoke('count_soft_deleted_older_than', { days });
}

/** One page of the Trash view plus the authoritative total. */
export interface TrashedListResult {
  items: TrashedRecordingSummary[];
  total: number;
}

/** List trashed recordings, newest deletion first. `total` is the
 *  authoritative trashed count (badge / "M in Trash" copy) — independent
 *  of pagination. */
export async function listTrashedRecordings(
  limit = 50,
  offset = 0,
): Promise<TrashedListResult> {
  return invoke('list_trashed_recordings', { limit, offset });
}

/** Restore EVERY recording in Trash. Returns the actual restored count. */
export async function restoreAllTrashed(): Promise<RestoreResult> {
  return invoke('restore_all_trashed');
}

/** Preview count for restore-by-date: how many recordings in Trash were
 *  moved there inside the half-open [startIso, endIso) window. Always the
 *  dedicated count command — never derived from paginated trash pages. */
export async function countRecordingsDeletedBetween(
  startIso: string,
  endIso: string,
): Promise<number> {
  return invoke('count_recordings_deleted_between', { startIso, endIso });
}

/** Restore every recording moved to Trash inside the half-open
 *  [startIso, endIso) window. Returns the ACTUAL restored count (a purge
 *  or concurrent restore may have changed the set since the preview). */
export async function restoreRecordingsDeletedBetween(
  startIso: string,
  endIso: string,
): Promise<RestoreResult> {
  return invoke('restore_recordings_deleted_between', { startIso, endIso });
}

/** Preview count for move-by-recorded-date-range: how many ACTIVE
 *  recordings were created inside the half-open [startIso, endIso) window.
 *  Always the dedicated count command — never derived from the paginated,
 *  filtered Active list. */
export async function countRecordingsCreatedBetween(
  startIso: string,
  endIso: string,
): Promise<number> {
  return invoke('count_recordings_created_between', { startIso, endIso });
}

/** Move every ACTIVE recording created inside the half-open
 *  [startIso, endIso) window to Trash. Returns the ACTUAL moved count plus
 *  the exact id set — the Undo toast restores exactly these ids, and a
 *  concurrent deletion may have shrunk the set since the preview. */
export async function deleteRecordingsCreatedBetween(
  startIso: string,
  endIso: string,
): Promise<DeleteAllResult> {
  return invoke('delete_recordings_created_between', { startIso, endIso });
}

export async function importAudioFile(filePath: string): Promise<string> {
  return invoke('import_audio_file', { filePath });
}

/** One purge-eligible tombstone in the "Purge Now" preview: the recording
 *  id plus the RAW tombstone identity (stored deletion timestamp). The
 *  backend re-verifies BOTH inside the purge transaction, so only the
 *  exact deletion the user reviewed can be purged. */
export interface TrashPurgeCandidate {
  id: string;
  deletedAt: string;
}

/** Backend "Purge Now" preview: the authoritative, all-DB candidate set —
 *  every trashed recording regardless of deletion/creation age (fresh and
 *  future-dated tombstones included), independent of any page or search
 *  filter — plus the count of trashed rows still mid-encryption (they are
 *  never purged; reported honestly so the dialog can say they'll be
 *  kept). */
export interface TrashPurgePreview {
  candidates: TrashPurgeCandidate[];
  protectedCount: number;
}

/** Result of the destructive "Purge Now" purge: ACTUAL counts, never
 *  fabricated. `purged` rows are permanently gone; `protected` were kept
 *  (mid-encryption — retry later); `changed` left the reviewed set
 *  (restored / re-trashed anew / gone) and need a new confirmation;
 *  `cleanupPending` means some audio removals did not complete in this
 *  call but have DURABLE COMMITTED cleanup intent — the background drain
 *  will finish them (crash, unlink failure, and ack failure all
 *  recover). `cleanupBlocked` (present since the Stage10 C2 drain) means
 *  some cleanup intents are NOT expected to complete automatically — a
 *  surviving owner, an identity/generation conflict, a replacement at
 *  the locator, or legacy-unbound work. Bounded flag only. */
export interface TrashPurgeResult {
  purged: number;
  protected: number;
  changed: number;
  cleanupPending: boolean;
  cleanupBlocked: boolean;
  /** Exact IDs permanently removed in this purge (used to evict in-memory
   *  edit state and prune stale Trash rows on reload failure). Optional for
   *  compatibility with mocks/older payloads. */
  purgedIds?: string[];
  /** Authoritative count of mid-encryption trashed rows still in Trash
   *  immediately after the purge transaction commits (covers both rows
   *  excluded at preview time and rows that became protected mid-flight).
   *  Optional for compatibility with mocks/older payloads. */
  remainingProtected?: number;
  /** PHI-safe per-category counts of blocked cleanup intents (diagnostic
   *  metadata only — never paths or PHI). Optional for compatibility with
   *  mocks/older payloads. */
  blockedByCategory?: Record<string, number>;
}

/** Payload emitted by the backend `"recordings-retention-updated"` event
 *  whenever the background retention sweeper purges expired Trash rows or
 *  auto-moves aged Active recordings to Trash. Counts and opaque IDs only
 *  (no PHI). */
export interface RecordingsRetentionUpdatedPayload {
  purgedCount: number;
  trashedCount: number;
  purgedIds: string[];
  /** Exact IDs auto-moved to Trash by the retention sweeper. Optional for
   *  compatibility with older backends/mocks. */
  trashedIds?: string[];
}

/** Preview the exact-set "Purge Now" candidate set from the backend. MUST
 *  be this dedicated command — never derived from the paginated trash
 *  list, the local search filter, or `trashedTotal`. */
export async function previewTrashPurge(): Promise<TrashPurgePreview> {
  return invoke('preview_trash_purge');
}

/** Permanently purge EXACTLY the reviewed candidates (frozen preview — the
 *  backend re-verifies each tombstone identity inside the transaction). */
export async function purgeTrashNow(
  candidates: TrashPurgeCandidate[],
): Promise<TrashPurgeResult> {
  return invoke('purge_trash_now', { candidates });
}
