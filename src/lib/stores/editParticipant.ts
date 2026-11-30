import { writable } from 'svelte/store';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import { EDIT_FRONTIER_FREEZE_EVENT, EDIT_FRONTIER_RESUME_EVENT, readyEditFrontier } from '../api/editOperations';
import { ackProducerPublishRendezvous } from '../api/generatedDrafts';
import { editLedger } from './editLedger.svelte';

/** App-owned, document-lifetime participant. Never retires retained editor work. */
class EditParticipant {
  private state = writable({ ready: false, message: '' });
  subscribe = this.state.subscribe;
  private ready = false;
  private serial = 0;
  private listeners: UnlistenFn[] = [];
  /** Session id captured at readiness — identifies this webview's
   * rendezvous acks to the backend (Stage17 R3 C1). */
  private sessionId: string | null = null;
  isReady(): boolean { return this.ready; }
  async start(): Promise<void> {
    this.stop();
    const serial = this.serial;
    try {
      // Install both BEFORE session readiness; freeze seals BEFORE any await.
      const freeze = await listen<{ attempt: string }>(EDIT_FRONTIER_FREEZE_EVENT, (event) => {
        if (serial !== this.serial) return;
        try {
          editLedger.freeze(event.payload.attempt);
          this.state.set({ ready: this.ready, message: 'Closing: editing is read-only until the backend resumes this attempt.' });
          void editLedger.acknowledgeFrozen(event.payload.attempt).catch(() => {
            if (serial === this.serial && editLedger.frozenAttemptId() === event.payload.attempt) {
              this.state.set({ ready: this.ready, message: 'Close refused: unsaved or uncertain edits are retained. Wait for backend resume, save or refresh/reconcile and retry, then close again.' });
            }
          });
        } catch {
          this.state.set({ ready: this.ready, message: 'Close could not reconcile the current attempt. Editing remains read-only; wait for backend resume.' });
        }
      });
      if (serial !== this.serial) { freeze(); return; }
      this.listeners.push(freeze);
      const resume = await listen<{ attempt: string }>(EDIT_FRONTIER_RESUME_EVENT, (event) => {
        if (serial === this.serial && editLedger.resume(event.payload.attempt)) {
          this.state.set({ ready: this.ready, message: 'Close cancelled. Retained edits can now be saved/reconciled; retry close afterwards.' });
        }
      });
      if (serial !== this.serial) { resume(); return; }
      this.listeners.push(resume);
      // Stage17 R3 (C1): the bounded producer publication rendezvous
      // responder. A producer about to publish asks every live frontend
      // participant whether its frontier for (recording, incarnation,
      // target + input fields) is clean. Dirty/unresolved local work
      // (unsaved typing, failed/conflicting/unacknowledged operations,
      // pre-Done TranscriptView input) answers DIRTY so the backend
      // retains a draft instead of overwriting. The listener only READS
      // ledger state and invokes the ack command — it never mutates the
      // ledger or the editor, so no reactive loop can form. An unready
      // participant never acks: the backend's bounded window classifies
      // silence as uncertain and retains the draft (fail-safe).
      const release = await listen<{ nonce: string }>('producer-publish-release', (event) => {
        if (serial === this.serial) editLedger.releasePublication(event.payload.nonce);
      });
      if (serial !== this.serial) { release(); return; }
      this.listeners.push(release);
      const rendezvous = await listen<{
        nonce: string;
        recording_id: string;
        incarnation: string;
        field: string;
        input_fields?: string[];
      }>('producer-publish-rendezvous', (event) => {
        if (serial !== this.serial || !this.ready || editLedger.isFrozen()) return;
        const p = event.payload;
        try {
          const sessionId = this.sessionId;
          if (!sessionId) return; // fail-safe silence
          const fields = [p.field, ...(p.input_fields ?? [])];
          const hasUnresolvedLocalWork = fields.some((f) => {
            const target = {
              recordingId: p.recording_id,
              incarnation: p.incarnation,
              field: f as Parameters<typeof editLedger.needsAttention>[0]['field'],
            };
            return editLedger.needsAttention(target);
          });
          // Input admission is sealed synchronously BEFORE invoking ACK. The
          // backend owns this nonce through its actual commit/rollback, not a
          // frontend timeout. Unrelated recordings/fields stay editable.
          const sealed = !hasUnresolvedLocalWork && editLedger.sealPublication(p.nonce, fields.map(f => ({
            recordingId: p.recording_id, incarnation: p.incarnation,
            field: f as Parameters<typeof editLedger.needsAttention>[0]['field'],
          })));
          void ackProducerPublishRendezvous(
            p.nonce,
            sessionId,
            sealed,
            hasUnresolvedLocalWork,
          ).then((accepted) => {
            if (!accepted) editLedger.releasePublication(p.nonce);
          }).catch(() => {
            // A lost ACK may already have reached the backend; keep sealed
            // until the backend's release (commit/rollback/timeout).
            // Ack delivery failed: the backend's bounded window treats
            // silence as uncertain — fail-safe, nothing to retry here.
          });
        } catch {
          // Dirty-check failure: stay silent (uncertain ⇒ draft retained).
        }
      });
      if (serial !== this.serial) { rendezvous(); return; }
      this.listeners.push(rendezvous);

      const session = await editLedger.ensureSession();
      if (serial !== this.serial) return;
      this.sessionId = session.sessionId;
      await readyEditFrontier(session.sessionId);
      if (serial !== this.serial) return;
      this.ready = true;
      this.state.set({ ready: true, message: editLedger.isFrozen() ? 'Closing: editing is read-only.' : '' });
    } catch {
      if (serial !== this.serial) return;
      this.ready = false;
      this.state.set({ ready: false, message: 'Editor participation unavailable. Retry initialization; reload predecessors must be explicitly reconciled/retired before readiness. Retained drafts are not discarded.' });
      throw new Error('Editor participation unavailable');
    }
  }
  stop(): void {
    this.serial++;
    this.ready = false;
    this.sessionId = null;
    this.listeners.splice(0).forEach((unlisten) => unlisten());
    this.state.set({ ready: false, message: '' });
  }
}
export const editParticipant = new EditParticipant();
