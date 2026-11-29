/**
 * Typed frontend client for the Stage15 E1b edit-protocol commands
 * (selected-e1-runtime-contract §2 — src-tauri/src/commands/edit_operations.rs).
 *
 * Wire discipline (S16-6): `sequence` and `expectedGeneration` cross the
 * boundary ONLY as canonical unsigned decimal STRINGS in 1..=2^63-1 —
 * a JS number cannot represent the full i64 range, so nothing here ever
 * calls Number() on a wire integer. Non-canonical values (leading zeros,
 * signs, fractions, exponent forms, overflow past i64::MAX) are refused
 * CLIENT-SIDE before any IPC, matching the backend's strict serde parse.
 *
 * Stage16 frontier additions: `acknowledge_edit_frontier` and the
 * `edit-frontier-freeze` / `edit-frontier-resume` event names are the
 * selected vocabulary for the close/menuquit/restart barrier. The backend
 * command is implemented by the Stage16 backend node — this client ships
 * first so the ledger participant and wiring can be built against it.
 */

import { invoke } from '@tauri-apps/api/core';

/** The closed seven-field content vocabulary (ContentField::as_str). */
export const CONTENT_FIELDS = [
  'transcript',
  'soap_note',
  'referral',
  'letter',
  'peer_discussion',
  'chat',
  'synopsis',
] as const;

export type ContentField = (typeof CONTENT_FIELDS)[number];

/** i64::MAX — the inclusive upper bound of the decimal wire range. */
const I64_MAX = 9223372036854775807n;

/**
 * True only for canonical unsigned decimal strings "1".."9223372036854775807":
 * no signs, leading zeros, fractions, exponent forms, whitespace, or
 * non-ASCII digits. Nothing is normalized — non-canonical refuses.
 */
export function isCanonicalDecimalString(value: unknown): value is string {
  if (typeof value !== 'string' || value.length === 0 || value.length > 19) return false;
  if (!/^[1-9][0-9]*$/.test(value)) return false;
  try {
    return BigInt(value) <= I64_MAX;
  } catch {
    return false;
  }
}

function requireCanonicalDecimal(label: string, value: string): void {
  if (!isCanonicalDecimalString(value)) {
    throw new Error(
      `${label} ${JSON.stringify(value)} is not a canonical decimal string in 1..9223372036854775807`,
    );
  }
}

function requireField(field: string): asserts field is ContentField {
  if (!(CONTENT_FIELDS as readonly string[]).includes(field)) {
    throw new Error(`field ${JSON.stringify(field)} is outside the closed seven-field vocabulary`);
  }
}

function requireNonEmpty(label: string, value: string): void {
  if (typeof value !== 'string' || value.length === 0) {
    throw new Error(`${label} must be a non-empty string`);
  }
}

/** The literal immutable wire payload for register/acknowledge (camelCase, strict). */
export interface EditOperationEnvelope {
  operationId: string;
  appEpoch: string;
  sessionId: string;
  recordingId: string;
  incarnation: string;
  field: ContentField;
  /** Canonical unsigned decimal string, 1..i64::MAX. */
  sequence: string;
  /** Canonical decimal string (may be "0" for a pristine field). */
  expectedGeneration: string;
  /** Exact field value; empty string means clear. */
  value: string;
}

/** Validate every envelope field client-side; refuses before any IPC. */
export function validateEditOperationEnvelope(envelope: EditOperationEnvelope): void {
  requireNonEmpty('operationId', envelope.operationId);
  requireNonEmpty('appEpoch', envelope.appEpoch);
  requireNonEmpty('sessionId', envelope.sessionId);
  requireNonEmpty('recordingId', envelope.recordingId);
  requireNonEmpty('incarnation', envelope.incarnation);
  requireField(envelope.field);
  requireCanonicalDecimal('sequence', envelope.sequence);
  // "0" is a valid pristine generation; canonical check admits it via a
  // special case here only (sequences themselves start at 1).
  if (envelope.expectedGeneration !== '0') {
    requireCanonicalDecimal('expectedGeneration', envelope.expectedGeneration);
  }
  if (typeof envelope.value !== 'string') {
    throw new Error('value must be a string (empty string means clear)');
  }
}

/** Durable receipt wire shape — every integer is a decimal string. */
export interface EditReceiptWire {
  operationId: string;
  appEpoch: string;
  sessionId: string;
  recordingId: string;
  incarnation: string;
  field: ContentField;
  sequence: string;
  valueDigest: string;
  expectedGeneration: string;
  resultGeneration: string;
  outcome: string;
}

/** Registry key echoed by register results. */
export interface OperationKey {
  operationId: string;
  appEpoch: string;
  sessionId: string;
  recordingId: string;
  incarnation: string;
  field: ContentField;
  sequence: string;
}

export type RegisterEditOperationResult = (
  | { status: 'accepted'; duplicate: boolean }
  | { status: 'stale'; highwater: string }
) &
  OperationKey;

export type SaveEditOperationResult =
  | { status: 'applied'; receipt: EditReceiptWire }
  | { status: 'replayed'; receipt: EditReceiptWire }
  | { status: 'stale'; highwater: string }
  | { status: 'conflict'; current_generation: string }
  | { status: 'refused'; reason: string }
  | { status: 'failed'; reason: string; retryable: boolean };

export type EditOperationStatusResult =
  | { status: 'pending' }
  | { status: 'inFlight' }
  | { status: 'applied'; receipt: EditReceiptWire; acknowledged: boolean }
  | { status: 'stale' }
  | { status: 'conflict'; current_generation: string }
  | { status: 'failed'; reason: string }
  | { status: 'refused'; reason: string };

export interface EditSessionInfo {
  sessionId: string;
  appEpoch: string;
}

/**
 * Ask the backend to issue an edit session. The session UUID is issued
 * and bound SERVER-SIDE to the live app epoch and actual webview
 * identity — the caller controls neither.
 */
export function beginEditSession(): Promise<EditSessionInfo> {
  return invoke('begin_edit_session');
}

/** Register an immutable edit operation (validated client-side first). */
export function registerEditOperation(
  envelope: EditOperationEnvelope,
): Promise<RegisterEditOperationResult> {
  validateEditOperationEnvelope(envelope);
  return invoke('register_edit_operation', { payload: envelope });
}

/** Save one registered operation; re-saving a committed op replays its receipt. */
export function saveEditOperation(operationId: string): Promise<SaveEditOperationResult> {
  requireNonEmpty('operationId', operationId);
  return invoke('save_edit_operation', { operationId });
}

/** Acknowledge by the EXACT envelope key — never recording/field alone. */
export function acknowledgeEditOperation(envelope: EditOperationEnvelope): Promise<void> {
  validateEditOperationEnvelope(envelope);
  return invoke('acknowledge_edit_operation', { payload: envelope });
}

/** Read-only status of one operation, session-scoped. */
export function getEditOperationStatus(
  sessionId: string,
  operationId: string,
): Promise<EditOperationStatusResult> {
  requireNonEmpty('sessionId', sessionId);
  requireNonEmpty('operationId', operationId);
  return invoke('get_edit_operation_status', { sessionId, operationId });
}

/** Retire a session; refuses while any of its operations is unresolved. */
export function retireEditSession(sessionId: string): Promise<void> {
  requireNonEmpty('sessionId', sessionId);
  return invoke('retire_edit_session', { sessionId });
}

// ── Stage16 frontier and coherent identity vocabulary ────────────────

export interface EditContentIdentities {
  appEpoch: string;
  sessionId: string;
  recordingId: string;
  incarnation: string;
  generations: Record<ContentField, string>;
}

/** After installing BOTH event listeners, before enabling editor input. */
export function readyEditFrontier(sessionId: string): Promise<void> {
  requireNonEmpty('sessionId', sessionId);
  return invoke('ready_edit_frontier', { sessionId });
}

/** Read only; adopting its base/value still requires a DELIVERY dirty-token,
 * selection and incarnation check in the editor wiring. Never auto-rebase. */
export async function getEditContentIdentities(session: EditSessionInfo, recordingId: string): Promise<EditContentIdentities> {
  requireNonEmpty('recordingId', recordingId);
  const result = await invoke<EditContentIdentities>('get_edit_content_identities', { sessionId: session.sessionId, recordingId });
  const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
  const fields: ContentField[] = ['transcript', 'soap_note', 'referral', 'letter', 'peer_discussion', 'chat', 'synopsis'];
  if (!result || result.appEpoch !== session.appEpoch || result.sessionId !== session.sessionId || result.recordingId !== recordingId ||
      [result.appEpoch, result.sessionId, result.recordingId, result.incarnation].some((s) => typeof s !== 'string' || !uuid.test(s)) ||
      !result.generations || Object.keys(result.generations).length !== fields.length || fields.some((f) => result.generations[f] !== '0' && !isCanonicalDecimalString(result.generations[f]))) {
    throw new Error('edit identity read mismatch or malformed coherent snapshot');
  }
  return result;
}


/** Selected event names for the shared close barrier (RC §5). */
export const EDIT_FRONTIER_FREEZE_EVENT = 'edit-frontier-freeze';
export const EDIT_FRONTIER_RESUME_EVENT = 'edit-frontier-resume';

/**
 * Participant acknowledgment for a closing attempt. The `attempt` UUID is
 * issued by the backend barrier helper shared by native close, menuquit
 * and updater restart; only the exact current attempt may resume.
 */
export function acknowledgeEditFrontier(attempt: string): Promise<void> {
  requireNonEmpty('attempt', attempt);
  return invoke('acknowledge_edit_frontier', { attempt });
}
