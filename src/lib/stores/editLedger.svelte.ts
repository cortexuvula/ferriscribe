/**
 * Synchronous in-memory edit ledger — Stage16 E1c frontend service
 * (selected-e1-runtime-contract §5, S16-1..6 + S16-15).
 *
 * Module-level and keyed (sessionId, recordingId, incarnation, field):
 * it lives OUTSIDE any component's lifetime. EditorTab mount/unmount,
 * recording selection switches and tab switches never clear it, and it
 * deliberately exposes no teardown path a component could call. There is
 * NO localStorage/sessionStorage/plaintext persistence and NO
 * crash-recovery promise — the ledger is memory-only for the process
 * lifetime; durability is the backend's job (edit receipts + replay).
 *
 * Invariants this module owns:
 * - Synchronous admission: `acceptInput` lands the value in memory and
 *   bumps the per-target dirty-frontier token BEFORE any debounce,
 *   registration, or network await. Transcript typing before Done is
 *   admitted the same way (drafts are never lost between keystrokes).
 * - Immutable envelopes: each committed change gets a fresh operation
 *   UUID; envelopes are frozen and never mutated after creation.
 * - Delivery-time frontier checks: every async continuation (register,
 *   save, acknowledge, status) compares the dirty token captured at send
 *   against the token at delivery. A delivery that lands after newer
 *   input is recorded on its own op but NEVER shows "Saved" and NEVER
 *   overwrites the latest text. Older inflight ops stay in history.
 * - "Saved" requires an EXACT matching durable acknowledgment: an
 *   applied AND acknowledged receipt whose envelope value equals the
 *   latest value, with the frontier unmoved since that op was sent.
 * - No silent conflict rebase: a conflicted envelope keeps its original
 *   expectedGeneration; retry-after-conflict requires an explicit
 *   `refreshGeneration` (coherent refresh) and then issues a NEW
 *   operation UUID. Retryable failures re-save the SAME op id (the
 *   backend replays the exact receipt on response loss).
 *
 * Identity capture: get_edit_content_identities is an authenticated,
 * coherent read-only backend API. The wiring must check dirty token,
 * selection and incarnation at DELIVERY before adopting its bases.
 * This ledger never fabricates identity or automatically rebases an op.
 *
 * Freeze/resume: synchronously seal INPUT admission and NEW dispatch
 * before any acknowledgment; refused input returns closing-read-only and
 * is NOT accepted work. All previously accepted/parked text remains in
 * memory. acknowledgeFrozen refuses unsettled work with resume/save/retry
 * guidance; already-dispatched continuations can finish under the seal.
 * Only the EXACT backend attempt event can resume. Real editor read-only
 * controls/listeners/readiness are wired by the following frontend node.
 */

import { writable } from 'svelte/store';

import {
  acknowledgeEditFrontier,
  acknowledgeEditOperation,
  beginEditSession,
  registerEditOperation,
  saveEditOperation,
  isCanonicalDecimalString,
  validateEditOperationEnvelope,
  type ContentField,
  type EditOperationEnvelope,
  type EditReceiptWire,
  type EditSessionInfo,
  type OperationKey,
} from '../api/editOperations';

/** Lifecycle of one operation (immutable envelope + mutable outcome). */
export type LedgerOpState =
  | 'draft'
  | 'registering'
  | 'registered'
  | 'saving'
  | 'applied'
  | 'acknowledged'
  | 'stale'
  | 'conflict'
  | 'failed'
  | 'refused'
  | 'registration-failed';

interface LedgerOp {
  /** Deep-frozen: history is immutable, changed values get NEW ops.
   *  Superseded acknowledged ops have their plaintext `value` pruned to ''
   *  (replacing the reference with a fresh frozen metadata envelope) to
   *  bound PHI residency in heap memory. */
  envelope: EditOperationEnvelope;
  state: LedgerOpState;
  /** Dirty-frontier token of the entry when this op was dispatched. */
  readonly tokenAtDispatch: number;
  receipt: EditReceiptWire | null;
  error: string | null;
  /** False when the backend reported a non-retryable failure for this opId. */
  retryable: boolean;
}

interface LedgerEntry {
  readonly sessionId: string;
  readonly recordingId: string;
  readonly incarnation: string;
  readonly field: ContentField;
  /** Newest admitted text — retained through unmount/failure/rejection. */
  latestValue: string | null;
  /** Bumped on EVERY synchronous admission; the delivery-time frontier. */
  dirtyToken: number;
  /** Next per-target sequence as a canonical decimal string. */
  nextSequence: string;
  /** Expected generation for the next operation (never silently rebased). */
  baseGeneration: string;
  conflictCurrentGeneration: string | null;
  /** True once refreshGeneration ran since the last conflict. */
  refreshedSinceConflict: boolean;
  ops: LedgerOp[];
  /** Input admitted while frozen (retained; applied on resume). */
  frozenPendingValue: string | null;
}

/** Address of one editable target. */
export interface EditTarget {
  recordingId: string;
  incarnation: string;
  field: ContentField;
}

export interface EnsureTargetOptions extends EditTarget {
  sessionId: string;
  /** Canonical decimal string; "0" for a pristine field. */
  baseGeneration: string;
}

/** Frontier report for the closing barrier. */
export interface FrozenReport {
  attempt: string;
  hasUnsettledWork: boolean;
  targets: Array<{
    recordingId: string;
    field: ContentField;
    dirty: boolean;
    inflightOperationIds: string[];
    unsettledOperationIds: string[];
  }>;
}

/** String-increment a canonical decimal (stays canonical; precision-safe). */
function nextDecimal(s: string): string {
  const digits = s.split('');
  let i = digits.length - 1;
  while (i >= 0) {
    if (digits[i] !== '9') {
      digits[i] = String(Number(digits[i]) + 1);
      return digits.join('');
    }
    digits[i] = '0';
    i--;
  }
  return '1' + digits.join('');
}

function deepFreeze<T>(value: T): T {
  if (value && typeof value === 'object') {
    Object.freeze(value);
    for (const v of Object.values(value as Record<string, unknown>)) deepFreeze(v);
  }
  return value;
}

const UNSETTLED_STATES: ReadonlySet<LedgerOpState> = new Set([
  'draft',
  'registering',
  'registered',
  'saving',
  'applied', // durable but unacknowledged: still retryable work
  'conflict',
  'failed',
  'refused',
  'registration-failed',
]);

const INFLIGHT_STATES: ReadonlySet<LedgerOpState> = new Set([
  'registering',
  'registered',
  'saving',
]);

function unsettled(entry: LedgerEntry, op: LedgerOp): boolean {
  if (!UNSETTLED_STATES.has(op.state)) return false;
  if (INFLIGHT_STATES.has(op.state)) return true;
  return !entry.ops.some((newer) => newer.state === 'acknowledged' &&
    BigInt(newer.envelope.sequence) > BigInt(op.envelope.sequence));
}

const OPERATION_KEY_FIELDS = ['operationId', 'appEpoch', 'sessionId', 'recordingId', 'incarnation', 'field', 'sequence'] as const;

function requireMatchingKey(key: OperationKey, envelope: EditOperationEnvelope): void {
  if (!key || OPERATION_KEY_FIELDS.some((field) => key[field] !== envelope[field])) {
    throw new Error('editLedger: mismatched operation key');
  }
}

async function requireMatchingReceipt(receipt: EditReceiptWire, envelope: EditOperationEnvelope): Promise<void> {
  requireMatchingKey(receipt, envelope);
  if (receipt.expectedGeneration !== envelope.expectedGeneration ||
      !isCanonicalDecimalString(receipt.resultGeneration) ||
      receipt.resultGeneration !== nextDecimal(envelope.expectedGeneration) || receipt.outcome !== 'applied') {
    throw new Error('editLedger: mismatched receipt identity or outcome');
  }
  // Same exact UTF-8 SHA-256/lowercase hex as EditOperation::value_digest.
  const bytes = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(envelope.value));
  const digest = Array.from(new Uint8Array(bytes), (b) => b.toString(16).padStart(2, '0')).join('');
  if (receipt.valueDigest !== digest) throw new Error('editLedger: mismatched receipt value digest');
}

class EditLedger {
  // Svelte's store contract, not a plain Map pretending to be reactive.
  private readonly changes = writable(this);
  readonly subscribe = this.changes.subscribe;
  private notify(): void { this.changes.set(this); }
  private session: EditSessionInfo | null = null;
  private sessionPromise: Promise<EditSessionInfo> | null = null;
  private entries = new Map<string, LedgerEntry>();
  /** Closing-attempt UUID while frozen (participant interface). */
  private frozenAttempt: string | null = null;
  private publications = new Map<string, EditTarget[]>();
  private releasedPublications = new Set<string>();
  /** In-flight acknowledge calls keyed by operationId (dedupes concurrent retries). */
  private acknowledgingOps = new Set<string>();
  /** Synchronous target-qualified input seal, installed BEFORE clean ACK. */
  sealPublication(nonce: string, targets: EditTarget[]): boolean {
    if (this.releasedPublications.has(nonce)) return false;
    this.publications.set(nonce, targets.map(t => ({ ...t })));
    this.notify();
    return true;
  }
  releasePublication(nonce: string): void {
    this.releasedPublications.add(nonce);
    this.publications.delete(nonce);
    this.notify();
  }
  publicationSealed(target: EditTarget): boolean {
    return [...this.publications.values()].some(ts => ts.some(t =>
      t.recordingId === target.recordingId && t.incarnation === target.incarnation && t.field === target.field));
  }

  /** Backend-issued session (memoized; one per process by contract). */
  ensureSession(): Promise<EditSessionInfo> {
    if (this.session) return Promise.resolve(this.session);
    if (!this.sessionPromise) {
      this.sessionPromise = beginEditSession().then((info) => {
        this.session = info;
        this.notify();
        return info;
      }).catch((error) => {
        // A subsequent explicit ensureSession may retry; never auto-retry.
        this.sessionPromise = null;
        this.notify();
        throw error;
      });
    }
    return this.sessionPromise;
  }

  private keyOf(target: EditTarget): string {
    const session = this.session;
    if (!session) throw new Error('editLedger: session not established (ensureSession first)');
    return `${session.sessionId}|${target.recordingId}|${target.incarnation}|${target.field}`;
  }

  /** Register (or re-register) an editable target with its base identity. */
  ensureTarget(opts: EnsureTargetOptions): void {
    if (opts.baseGeneration !== '0' && !isCanonicalDecimalString(opts.baseGeneration)) {
      throw new Error(`baseGeneration ${opts.baseGeneration} is not a canonical decimal string`);
    }
    const key = `${opts.sessionId}|${opts.recordingId}|${opts.incarnation}|${opts.field}`;
    const existing = this.entries.get(key);
    if (existing) {
      // Selection switch back to a known target: never clobber retained
      // state; adopt the caller's view only if it is fresher truth about
      // the durable base, and only when nothing local is unsettled.
      return;
    }
    this.entries.set(key, {
      sessionId: opts.sessionId,
      recordingId: opts.recordingId,
      incarnation: opts.incarnation,
      field: opts.field,
      latestValue: null,
      dirtyToken: 0,
      nextSequence: '1',
      baseGeneration: opts.baseGeneration,
      conflictCurrentGeneration: null,
      refreshedSinceConflict: true,
      ops: [],
      frozenPendingValue: null,
    });
    this.notify();
  }

  private entryOf(target: EditTarget): LedgerEntry {
    const entry = this.entries.get(this.keyOf(target));
    if (!entry) {
      throw new Error(
        `editLedger: unknown target ${target.recordingId}/${target.field} (ensureTarget first)`,
      );
    }
    return entry;
  }

  /**
   * Synchronously admit a user-input value (S16-1). Runs BEFORE debounce,
   * registration, or any network await — it is pure memory work and
   * cannot await. While frozen admission is REFUSED explicitly and no
   * value/token is changed. Prior accepted/parked values stay retained.
   * An accepted input returns its new dirty-frontier token; refusal
   * returns a discriminated read-only signal for the editor wiring.
   */
  acceptInput(target: EditTarget, value: string): number | { accepted: false; attempt: string; reason: 'closing-read-only' } {
    // Seal BEFORE touching the target: even a newly selected target cannot
    // accept memory-only work after the clean acknowledgment. The caller
    // must render read-only and restore its displayed value on refusal.
    if (this.frozenAttempt !== null) {
      return { accepted: false, attempt: this.frozenAttempt, reason: 'closing-read-only' };
    }
    if (this.publicationSealed(target)) return { accepted: false, attempt: 'publication', reason: 'closing-read-only' };
    const entry = this.entryOf(target);
    entry.latestValue = value;
    entry.dirtyToken += 1;
    this.notify();
    return entry.dirtyToken;
  }

  /** Newest admitted text (including input parked during a freeze). */
  getLatest(target: EditTarget): string | null {
    const entry = this.entries.get(this.safeKeyOf(target));
    if (!entry) return null;
    return entry.frozenPendingValue ?? entry.latestValue;
  }

  private safeKeyOf(target: EditTarget): string {
    if (!this.session) return '';
    return `${this.session.sessionId}|${target.recordingId}|${target.incarnation}|${target.field}`;
  }

  /**
   * Saved ONLY for an exact matching durable acknowledgment (S16-5): an
   * acknowledged receipt whose envelope value equals the latest value,
   * with the frontier unmoved since that op was dispatched.
   */
  isSaved(target: EditTarget): boolean {
    const entry = this.entries.get(this.safeKeyOf(target));
    if (!entry || entry.frozenPendingValue !== null) return false;
    const latest = entry.latestValue;
    if (latest === null) return false;
    const match = entry.ops.find(
      (op) =>
        op.state === 'acknowledged' &&
        op.envelope.value === latest &&
        op.tokenAtDispatch === entry.dirtyToken,
    );
    return match !== undefined;
  }

  /** The exact durable receipt behind the current Saved state, if any. */
  savedReceipt(target: EditTarget): EditReceiptWire | null {
    const entry = this.entries.get(this.safeKeyOf(target));
    if (!entry || entry.frozenPendingValue !== null) return null;
    return [...entry.ops].reverse().find((op) =>
      op.state === 'acknowledged' && op.tokenAtDispatch === entry.dirtyToken &&
      op.envelope.value === entry.latestValue)?.receipt ?? null;
  }

  operationIds(target: EditTarget): string[] {
    return this.entryOf(target).ops.map((op) => op.envelope.operationId);
  }

  /** Id of the most recently dispatched operation (null before first commit). */
  currentOperationId(target: EditTarget): string | null {
    const ops = this.entryOf(target).ops;
    return ops.length ? ops[ops.length - 1].envelope.operationId : null;
  }

  opState(target: EditTarget, operationId: string): LedgerOpState | null {
    return this.entryOf(target).ops.find((op) => op.envelope.operationId === operationId)?.state ?? null;
  }

  opStates(target: EditTarget): LedgerOpState[] {
    return this.entryOf(target).ops.map((op) => op.state);
  }

  /** True if an operation for the target's current dirtyToken is already in
   *  flight (registering, registered, or saving) — prevents duplicate dispatch
   *  when debounce timers or manual retries overlap. */
  hasInFlightForCurrentToken(target: EditTarget): boolean {
    const entry = this.entries.get(this.safeKeyOf(target));
    if (!entry) return false;
    return entry.ops.some(
      (op) => op.tokenAtDispatch === entry.dirtyToken && INFLIGHT_STATES.has(op.state),
    );
  }

  /** Whether a failed operation is marked retryable with the same operationId. */
  isOpRetryable(target: EditTarget, operationId: string): boolean {
    const op = this.entryOf(target).ops.find((o) => o.envelope.operationId === operationId);
    return op ? op.retryable : false;
  }

  /** Frozen (immutable) view of one operation's envelope. */
  envelopeOf(target: EditTarget, operationId: string): Readonly<EditOperationEnvelope> | null {
    return this.entryOf(target).ops.find((op) => op.envelope.operationId === operationId)?.envelope ?? null;
  }

  conflictCurrentGeneration(target: EditTarget): string | null {
    return this.entryOf(target).conflictCurrentGeneration;
  }

  /** True when the target has retryable/attention-worthy work (S16-15). */
  needsAttention(target: EditTarget): boolean {
    const entry = this.entries.get(this.safeKeyOf(target));
    if (!entry) return false;
    if (entry.frozenPendingValue !== null) return true;
    if (entry.conflictCurrentGeneration !== null) return true;
    if (entry.ops.some((op) => unsettled(entry, op))) return true;
    return !this.isSaved(target) && entry.latestValue !== null;
  }

  /**
   * Commit the current value: synchronous admission (if the value is new)
   * followed by register → save → acknowledge. The returned promise
   * settles when the pipeline reaches a terminal or waiting state; IPC
   * failures are captured into op state (surfaced via needsAttention),
   * never swallowed and never discarding the value.
   */
  async commit(target: EditTarget, value: string): Promise<void> {
    if (this.frozenAttempt !== null) {
      throw new Error(`editLedger: dispatch frozen by closing attempt ${this.frozenAttempt}`);
    }
    if (this.publicationSealed(target)) {
      throw new Error('editLedger: dispatch sealed by active publication');
    }
    const entry = this.entryOf(target);
    if (entry.latestValue !== value) {
      const admitted = this.acceptInput(target, value);
      if (typeof admitted !== 'number') {
        throw new Error(`editLedger: input refused (${admitted.reason})`);
      }
    }
    const envelope: EditOperationEnvelope = deepFreeze({
      operationId: crypto.randomUUID(),
      appEpoch: this.requireSession().appEpoch,
      sessionId: this.requireSession().sessionId,
      recordingId: target.recordingId,
      incarnation: target.incarnation,
      field: target.field,
      sequence: entry.nextSequence,
      expectedGeneration: entry.baseGeneration,
      value,
    });
    validateEditOperationEnvelope(envelope);
    const tokenAtDispatch = entry.dirtyToken;
    const op: LedgerOp = {
      envelope,
      state: 'registering',
      tokenAtDispatch,
      receipt: null,
      error: null,
      retryable: true,
    };
    entry.ops.push(op);
    entry.nextSequence = nextDecimal(entry.nextSequence);
    this.notify();
    await this.dispatch(entry, op);
  }

  private requireSession(): EditSessionInfo {
    if (!this.session) throw new Error('editLedger: session not established');
    return this.session;
  }

  /** register → save → acknowledge pipeline for one op. */
  private async dispatch(entry: LedgerEntry, op: LedgerOp): Promise<void> {
    try {
      const result = await registerEditOperation(op.envelope);
      requireMatchingKey(result, op.envelope);
      if (result.status === 'stale') {
        op.state = 'stale';
        return;
      }
      if (result.status !== 'accepted') throw new Error('editLedger: invalid register result');
      op.state = 'registered';
    } catch (err) {
      op.state = 'registration-failed';
      op.error = err instanceof Error ? err.message : String(err);
      return;
    } finally {
      this.notify();
    }
    await this.runSave(entry, op);
  }

  /** Save + acknowledge one op (also the retrySave path). */
  private async runSave(entry: LedgerEntry, op: LedgerOp): Promise<void> {
    op.state = 'saving';
    this.notify();
    let result;
    try {
      result = await saveEditOperation(op.envelope.operationId);
      if (result.status === 'applied' || result.status === 'replayed') {
        // Snapshot before the digest await; no mutable foreign receipt survives.
        result = { ...result, receipt: deepFreeze({ ...result.receipt }) };
        await requireMatchingReceipt(result.receipt, op.envelope);
      }
    } catch (err) {
      // IPC-level failure: the durable worker is backend-owned; the op
      // stays retryable with its value retained.
      op.state = 'failed';
      op.error = err instanceof Error ? err.message : String(err);
      this.notify();
      return;
    }
    try {
    switch (result.status) {
      case 'applied':
      case 'replayed': {
        op.receipt = deepFreeze({ ...result.receipt });
        op.state = 'applied';
        // Durable truth advances the base for the NEXT operation (same
        // session lineage); this never mutates THIS op's envelope.
        // Replays and reordered older responses cannot move the base backwards.
        if (BigInt(result.receipt.resultGeneration) > BigInt(entry.baseGeneration)) {
          entry.baseGeneration = result.receipt.resultGeneration;
        }
        await this.runAcknowledge(entry, op);
        return;
      }
      case 'stale':
        op.state = 'stale';
        return;
      case 'conflict':
        op.state = 'conflict';
        entry.conflictCurrentGeneration = result.current_generation;
        entry.refreshedSinceConflict = false;
        op.error = `expected generation ${op.envelope.expectedGeneration} moved to ${result.current_generation}`;
        return;
      case 'refused':
        op.state = 'refused';
        op.error = result.reason;
        return;
      case 'failed':
        op.state = 'failed';
        op.retryable = result.retryable;
        op.error = result.reason;
        return;
    }
    } finally {
      this.notify();
    }
  }

  /** Prune plaintext PHI from superseded historical acknowledged ops on
   *  `entry`, keeping metadata (operationId, sequence, expectedGeneration)
   *  intact and frozen while releasing prior full-document strings for GC. */
  private pruneSupersededAcknowledgedPlaintext(entry: LedgerEntry, newestAcked: LedgerOp): void {
    const newestSeq = BigInt(newestAcked.envelope.sequence);
    for (const older of entry.ops) {
      if (
        older !== newestAcked &&
        older.state === 'acknowledged' &&
        BigInt(older.envelope.sequence) < newestSeq &&
        older.envelope.value !== ''
      ) {
        older.envelope = deepFreeze({ ...older.envelope, value: '' });
      }
    }
  }

  private async runAcknowledge(entry: LedgerEntry, op: LedgerOp): Promise<void> {
    if (op.state === 'acknowledged') return;
    const opId = op.envelope.operationId;
    if (this.acknowledgingOps.has(opId)) return;
    this.acknowledgingOps.add(opId);
    try {
      await acknowledgeEditOperation(op.envelope);
      op.state = 'acknowledged';
      this.pruneSupersededAcknowledgedPlaintext(entry, op);
    } catch (err) {
      // Durable but unacknowledged: stays 'applied', retryable.
      op.error = err instanceof Error ? err.message : String(err);
    } finally {
      this.acknowledgingOps.delete(opId);
      this.notify();
    }
  }

  /** Retry the acknowledgment of the newest applied-unacknowledged op. */
  async retryAcknowledge(target: EditTarget): Promise<void> {
    const entry = this.entryOf(target);
    const op = [...entry.ops].reverse().find((o) => o.state === 'applied');
    if (!op) throw new Error('editLedger: no applied-unacknowledged operation to acknowledge');
    await this.runAcknowledge(entry, op);
  }

  /**
   * Retry the save of one op with the SAME operation id — the backend
   * replays the exact receipt on response loss (no second write).
   */
  async retrySave(target: EditTarget, operationId: string): Promise<void> {
    const entry = this.entryOf(target);
    const op = entry.ops.find((o) => o.envelope.operationId === operationId);
    if (!op) throw new Error(`editLedger: unknown operation ${operationId}`);
    if (op.state === 'acknowledged') return;
    if (op.state === 'failed' && !op.retryable) {
      throw new Error(`editLedger: operation ${operationId} failed permanently and is not retryable`);
    }
    await this.runSave(entry, op);
  }

  /**
   * Explicit coherent refresh after a conflict (no silent rebase): the
   * caller has re-read the true current generation and chooses to
   * continue from it.
   */
  refreshGeneration(target: EditTarget, currentGeneration: string): void {
    if (!isCanonicalDecimalString(currentGeneration)) {
      throw new Error(`currentGeneration ${currentGeneration} is not a canonical decimal string`);
    }
    const entry = this.entryOf(target);
    entry.baseGeneration = currentGeneration;
    entry.conflictCurrentGeneration = null;
    entry.refreshedSinceConflict = true;
    this.notify();
  }

  /**
   * Retry after conflict/registration failure with a NEW operation UUID
   * carrying the latest retained text. Requires refreshGeneration after a
   * conflict (blind retry would be a silent rebase).
   */
  async retryNew(target: EditTarget): Promise<void> {
    const entry = this.entryOf(target);
    if (!entry.refreshedSinceConflict) {
      throw new Error(
        'editLedger: conflict pending — refreshGeneration (coherent refresh) required before retryNew',
      );
    }
    const value = entry.frozenPendingValue ?? entry.latestValue;
    if (value === null) throw new Error('editLedger: nothing to retry');
    await this.commit(target, value);
  }

  // ── Freeze/resume participant interface (S16-7/8 frontend half) ────

  /**
   * Conservative, actionable pre-freeze debounce policy: no implicit save
   * or rebase under a seal. Inflight continuations may finish; otherwise
   * refuse and retain every accepted value/op. Exact resume, save/retry,
   * then a NEW close attempt is the positive flow.
   */
  async acknowledgeFrozen(attempt: string): Promise<void> {
    if (this.frozenReport(attempt).hasUnsettledWork) {
      throw new Error('editLedger: retained unsaved edits — resume this attempt, save/reconcile, then retry close');
    }
    await acknowledgeEditFrontier(attempt);
    // A cancellation/resume/retry while IPC was pending must not certify
    // a different attempt. No automatic admission reopening on IPC error.
    if (this.frozenAttempt !== attempt) throw new Error('editLedger: frontier attempt changed during acknowledgment');
  }

  /** Freeze input admission AND dispatch synchronously before any await. */
  freeze(attempt: string): void {
    if (this.frozenAttempt !== null && this.frozenAttempt !== attempt) {
      throw new Error(`editLedger: already frozen by attempt ${this.frozenAttempt}`);
    }
    this.frozenAttempt = attempt;
    this.notify();
  }

  /** True while a closing attempt holds the frontier frozen. */
  isFrozen(): boolean {
    return this.frozenAttempt !== null;
  }

  /** The current closing attempt UUID, or null. */
  frozenAttemptId(): string | null {
    return this.frozenAttempt;
  }

  /**
   * Resume input admission. Only the EXACT current attempt may resume;
   * any other attempt (stale/foreign) is refused with false and changes
   * nothing.
   */
  resume(attempt: string): boolean {
    if (this.frozenAttempt === null || attempt !== this.frozenAttempt) return false;
    // Re-admit anything typed during the freeze.
    for (const entry of this.entries.values()) {
      if (entry.frozenPendingValue !== null) {
        entry.latestValue = entry.frozenPendingValue;
        entry.frozenPendingValue = null;
        entry.dirtyToken += 1;
      }
    }
    this.frozenAttempt = null;
    this.notify();
    return true;
  }

  /**
   * Frontier report for the barrier: every target with accepted-but-
   * unsettled work (dirty text, inflight register/save, unacknowledged
   * receipts, conflicts, retryable failures, or input parked during the
   * freeze). Uncertainty must REFUSE exit — the wiring relays this via
   * acknowledge_edit_frontier.
   */
  frozenReport(attempt: string): FrozenReport {
    if (this.frozenAttempt !== attempt) {
      throw new Error(`editLedger: not frozen by attempt ${attempt}`);
    }
    const targets = [...this.entries.values()].map((entry) => ({
      recordingId: entry.recordingId,
      field: entry.field,
      dirty: !this.isSaved({ recordingId: entry.recordingId, incarnation: entry.incarnation, field: entry.field }) && (entry.latestValue !== null || entry.frozenPendingValue !== null),
      inflightOperationIds: entry.ops
        .filter((op) => INFLIGHT_STATES.has(op.state))
        .map((op) => op.envelope.operationId),
      unsettledOperationIds: entry.ops
        .filter((op) => unsettled(entry, op))
        .map((op) => op.envelope.operationId),
    }));
    return {
      attempt,
      hasUnsettledWork: targets.some((t) => t.dirty || t.inflightOperationIds.length > 0 || t.unsettledOperationIds.length > 0),
      targets,
    };
  }

  /**
   * Evict all in-memory edit entries and publication seals for recordings
   * that have been permanently purged from the backend. Prevents purged PHI
   * from lingering in heap memory and prevents unsettled drafts for deleted
   * recordings from deadlocking the closing edit-frontier barrier.
   */
  evictRecordings(ids: readonly string[]): void {
    if (ids.length === 0) return;
    const idSet = new Set(ids);
    let changed = false;
    for (const [key, entry] of this.entries) {
      if (idSet.has(entry.recordingId)) {
        entry.latestValue = null;
        entry.frozenPendingValue = null;
        entry.ops = [];
        this.entries.delete(key);
        changed = true;
      }
    }
    for (const [nonce, targets] of this.publications) {
      const remaining = targets.filter((t) => !idSet.has(t.recordingId));
      if (remaining.length !== targets.length) {
        changed = true;
        if (remaining.length === 0) {
          this.publications.delete(nonce);
        } else {
          this.publications.set(nonce, remaining);
        }
      }
    }
    if (changed) this.notify();
  }

  /** Test-only: wipe all state between tests. Never called by product code. */
  resetForTests(): void {
    this.session = null;
    this.sessionPromise = null;
    this.entries = new Map();
    this.publications.clear();
    this.releasedPublications.clear();
    this.acknowledgingOps.clear();
    this.frozenAttempt = null;
    this.notify();
  }
}

export const editLedger = new EditLedger();
