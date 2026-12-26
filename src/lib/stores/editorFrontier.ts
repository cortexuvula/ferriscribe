import { writable } from 'svelte/store';
import { CONTENT_FIELDS, getEditContentIdentities, type ContentField, type EditContentIdentities } from '../api/editOperations';
import { editLedger, type EditTarget } from './editLedger.svelte';
import { editParticipant } from './editParticipant';

/** Document-lifetime adapter: tokens survive component/tab/recording switches.
 * Memory only. No persistence and no crash/reload recovery claim.
 */
class EditorFrontier {
  private changes = writable(0);
  subscribe = this.changes.subscribe;
  private revision = 0;
  private identities = new Map<string, EditContentIdentities>();
  private tokens = new Map<string, number>();
  private key(t: EditTarget): string { return `${t.recordingId}|${t.incarnation}|${t.field}`; }
  private notify(): void { this.changes.set(++this.revision); }
  /**
   * Evict all frontier state (pending autosave timers, queued save promises,
   * dirty tokens, and cached identities) for permanently purged recordings.
   * Call alongside `editLedger.evictRecordings(ids)` so no timers fire or
   * stale identities linger for deleted rows.
   */
  evictRecordings(ids: readonly string[]): void {
    if (ids.length === 0) return;
    const idSet = new Set(ids);
    const keyMatches = (key: string): boolean => idSet.has(key.split('|', 1)[0]);
    let changed = false;
    for (const [key, timer] of this.timers) {
      if (keyMatches(key)) {
        clearTimeout(timer);
        this.timers.delete(key);
        changed = true;
      }
    }
    for (const key of [...this.saves.keys()]) {
      if (keyMatches(key)) {
        this.saves.delete(key);
        changed = true;
      }
    }
    for (const key of [...this.tokens.keys()]) {
      if (keyMatches(key)) {
        this.tokens.delete(key);
        changed = true;
      }
    }
    for (const id of idSet) {
      if (this.identities.delete(id)) {
        changed = true;
      }
    }
    if (changed) this.notify();
  }
  /** Test-only fixture reset; never called by product lifecycle. */
  resetForTests(): void {
    this.timers.forEach(clearTimeout);
    this.timers.clear();
    this.saves.clear();
    this.identities.clear();
    this.tokens.clear();
    this.notify();
  }
  identity(id: string): EditContentIdentities | undefined { return this.identities.get(id); }
  target(id: string, field: ContentField): EditTarget | null {
    const i = this.identity(id);
    return i ? { recordingId: id, incarnation: i.incarnation, field } : null;
  }
  token(target: EditTarget): number { return this.tokens.get(this.key(target)) ?? 0; }
  capture(id: string) {
    const i = this.identity(id);
    return { id, incarnation: i?.incarnation ?? null, generations: i ? JSON.stringify(CONTENT_FIELDS.map((f) => i.generations[f])) : null,
      tokens: CONTENT_FIELDS.map((field) => i ? this.token({ recordingId: id, incarnation: i.incarnation, field }) : 0),
      operations: CONTENT_FIELDS.map((field) => {
        if (!i) return '';
        const target = { recordingId: id, incarnation: i.incarnation, field };
        return JSON.stringify([editLedger.currentOperationId(target), editLedger.opStates(target), editLedger.savedReceipt(target)?.resultGeneration ?? null]);
      }) };
  }
  matches(snapshot: ReturnType<EditorFrontier['capture']>): boolean {
    const now = this.capture(snapshot.id);
    return snapshot.incarnation === now.incarnation && snapshot.generations === now.generations && snapshot.tokens.every((t, n) => t === now.tokens[n]) && snapshot.operations.every((op, n) => op === now.operations[n]);
  }
  /** Callers must also check selection/request identity at DELIVERY. */
  async readIdentity(id: string): Promise<EditContentIdentities> {
    return getEditContentIdentities(await editLedger.ensureSession(), id);
  }
  adoptIdentity(i: EditContentIdentities): void {
    const previous = this.identity(i.recordingId);
    // An old incarnation with retained work is never rebound to a new row.
    if (previous && previous.incarnation !== i.incarnation && this.hasDraft(i.recordingId)) {
      throw new Error('Recording incarnation changed. Previous edits remain retained; reconcile before editing the replacement.');
    }
    for (const field of CONTENT_FIELDS) {
      const target = { recordingId: i.recordingId, incarnation: i.incarnation, field };
      editLedger.ensureTarget({ ...target, sessionId: i.sessionId, baseGeneration: i.generations[field] });
      if (previous?.incarnation === i.incarnation && !editLedger.needsAttention(target) &&
          i.generations[field] !== '0') {
        editLedger.refreshGeneration(target, i.generations[field]);
      }
    }
    this.identities.set(i.recordingId, i);
    this.notify();
  }
  async prepare(id: string, stillSelected: () => boolean): Promise<void> {
    const snapshot = this.capture(id);
    const identity = await this.readIdentity(id);
    if (!stillSelected() || !this.matches(snapshot)) return;
    this.adoptIdentity(identity);
  }
  admit(target: EditTarget, value: string): boolean {
    if (!editParticipant.isReady()) return false;
    const identity = this.identity(target.recordingId);
    if (!identity || identity.incarnation !== target.incarnation) return false;
    const token = editLedger.acceptInput(target, value);
    if (typeof token !== 'number') return false;
    this.tokens.set(this.key(target), token);
    this.notify();
    return true;
  }
  private timers = new Map<string, ReturnType<typeof setTimeout>>();
  private saves = new Map<string, Promise<void>>();
  hasPendingTimer(target: EditTarget): boolean {
    return this.timers.has(this.key(target));
  }
  schedule(target: EditTarget, value: string): void {
    const key = this.key(target);
    const timer = this.timers.get(key);
    if (timer) clearTimeout(timer);
    this.timers.set(key, setTimeout(() => {
      this.timers.delete(key);
      this.notify();
      void this.save(target, value);
    }, 1000));
    this.notify();
  }
  async save(target: EditTarget, value: string): Promise<void> {
    const key = this.key(target);
    const previous = this.saves.get(key) ?? Promise.resolve();
    const task = previous.then(async () => {
      // Never dispatch a superseded value, duplicate an already-saved or
      // in-flight op for the current token, nor fabricate resume under a seal.
      if (
        editLedger.getLatest(target) !== value ||
        editLedger.isFrozen() ||
        editLedger.publicationSealed(target) ||
        editLedger.isSaved(target) ||
        editLedger.hasInFlightForCurrentToken(target)
      ) {
        return;
      }
      await editLedger.commit(target, value);
    }).catch(() => {
      // Work remains in the ledger; UI derives actionable unsaved state.
    });
    this.saves.set(key, task);
    await task;
    if (this.saves.get(key) === task) this.saves.delete(key);
    this.notify();
  }
  async retry(target: EditTarget): Promise<void> {
    if (editLedger.isFrozen()) throw new Error('Wait for backend resume before retrying.');
    const key = this.key(target);
    const timer = this.timers.get(key);
    if (timer) {
      clearTimeout(timer);
      this.timers.delete(key);
      this.notify();
    }
    const previous = this.saves.get(key) ?? Promise.resolve();
    let retryError: unknown = null;
    const task = previous.then(async () => {
      if (editLedger.isFrozen()) throw new Error('Wait for backend resume before retrying.');
      if (editLedger.isSaved(target) || editLedger.hasInFlightForCurrentToken(target)) return;
      const states = editLedger.opStates(target);
      const op = editLedger.currentOperationId(target);
      const state = op ? editLedger.opState(target, op) : null;
      if (state === 'applied') await editLedger.retryAcknowledge(target);
      else if (state === 'failed' && op && editLedger.isOpRetryable(target, op)) {
        await editLedger.retrySave(target, op);
      } else if (states.includes('conflict') && editLedger.conflictCurrentGeneration(target) !== null) {
        throw new Error('Refresh current identity, reconcile retained text, then retry as a new operation.');
      } else await editLedger.retryNew(target);
    }).catch((err) => {
      retryError = err;
    });
    this.saves.set(key, task);
    await task;
    if (this.saves.get(key) === task) this.saves.delete(key);
    this.notify();
    if (retryError !== null) throw retryError;
  }
  hasDraft(id: string): boolean {
    return CONTENT_FIELDS.some((field) => { const t = this.target(id, field); return t !== null && editLedger.needsAttention(t); });
  }
  hasAnyDraft(): boolean {
    for (const id of this.identities.keys()) {
      if (this.hasDraft(id)) return true;
    }
    return false;
  }
  /** Overlay any active draft or matching acknowledged receipt onto `durable`
   *  without coercing `null` to `""` when no local edit exists for `target`. */
  overlay(target: EditTarget, durable: string | null): string | null {
    const latest = editLedger.getLatest(target);
    if (editLedger.needsAttention(target)) return latest ?? durable;
    const receipt = editLedger.savedReceipt(target);
    const identity = this.identity(target.recordingId);
    if (latest !== null && receipt && identity &&
        identity.appEpoch === receipt.appEpoch && identity.sessionId === receipt.sessionId &&
        identity.recordingId === receipt.recordingId && identity.incarnation === receipt.incarnation &&
        receipt.recordingId === target.recordingId && receipt.incarnation === target.incarnation &&
        receipt.field === target.field && BigInt(identity.generations[target.field]) <= BigInt(receipt.resultGeneration)) {
      return latest;
    }
    return durable;
  }
  value(target: EditTarget, durable: string): string {
    return this.overlay(target, durable) ?? durable;
  }
  /** Explicit refresh retains text, fences response, never edits old envelopes. */
  async refresh(target: EditTarget, stillSelected: () => boolean): Promise<boolean> {
    const snapshot = this.capture(target.recordingId);
    const identity = await this.readIdentity(target.recordingId);
    if (!stillSelected() || !this.matches(snapshot) || identity.incarnation !== target.incarnation) return false;
    const generation = identity.generations[target.field];
    if (generation !== '0') editLedger.refreshGeneration(target, generation);
    else if (editLedger.operationIds(target).some((id) => editLedger.envelopeOf(target, id)?.expectedGeneration !== '0')) {
      throw new Error('Identity generation moved backwards; retained work cannot be rebased.');
    }
    this.identities.set(identity.recordingId, identity);
    this.notify();
    return true;
  }
}
export const editorFrontier = new EditorFrontier();
