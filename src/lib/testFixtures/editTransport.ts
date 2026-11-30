/** Synthetic external Tauri boundary only; real API/ledger/participant/adapter. */
import { vi } from 'vitest';
import { createHash } from 'node:crypto';
import { CONTENT_FIELDS, type ContentField, type EditOperationEnvelope } from '../api/editOperations';
import { editLedger } from '../stores/editLedger.svelte';
import { editParticipant } from '../stores/editParticipant';
import { editorFrontier } from '../stores/editorFrontier';
export const RECORDING_ID = '11111111-1111-4111-8111-111111111111';
export const OTHER_ID = '22222222-2222-4222-8222-222222222222';
export const INCARNATION = '33333333-3333-4333-8333-333333333333';
const SESSION = { appEpoch: '44444444-4444-4444-8444-444444444444', sessionId: '55555555-5555-4555-8555-555555555555' };
export function deferred<T = void>() {
  let resolve!: (value: T | PromiseLike<T>) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((a, b) => { resolve = a; reject = b; });
  return { promise, resolve, reject };
}
export function syntheticTransport(invoke: ReturnType<typeof vi.fn>, listen: ReturnType<typeof vi.fn>) {
  editParticipant.stop();
  editorFrontier.resetForTests();
  editLedger.resetForTests();
  const operations = new Map<string, EditOperationEnvelope>();
  const events = new Map<string, (event: { payload: { attempt: string } }) => void>();
  const generations = Object.fromEntries(CONTENT_FIELDS.map((f) => [f, '1'])) as Record<ContentField, string>;
  const control = {
    operations, events, generations, incarnation: INCARNATION, failRegister: false,
    conflict: false, saveGate: null as Promise<void> | null, ackGate: null as Promise<void> | null,
    readGate: null as Promise<void> | null, listenerGate: null as Promise<void> | null,
    record: null as unknown,
    identity: (recordingId = RECORDING_ID) => ({ ...SESSION, recordingId, incarnation: control.incarnation, generations: { ...generations } }),
  };
  listen.mockImplementation(async (event: string, callback: (event: { payload: { attempt: string } }) => void) => {
    if (control.listenerGate) await control.listenerGate;
    events.set(event, callback);
    return () => { if (events.get(event) === callback) events.delete(event); };
  });
  invoke.mockImplementation(async (command: string, args: Record<string, unknown> = {}) => {
    switch (command) {
      case 'begin_edit_session': return SESSION;
      case 'ready_edit_frontier':
        if (!events.has('edit-frontier-freeze') || !events.has('edit-frontier-resume')) throw new Error('readiness before listeners');
        return;
      case 'get_edit_content_identities': {
        const response = control.identity(args.recordingId as string);
        if (control.readGate) await control.readGate;
        return response;
      }
      case 'get_recording': return control.record;
      case 'register_edit_operation': {
        if (control.failRegister) throw new Error('synthetic registration refusal');
        const op = args.payload as EditOperationEnvelope;
        operations.set(op.operationId, op);
        return { status: 'accepted', duplicate: false, ...op };
      }
      case 'save_edit_operation': {
        if (control.saveGate) await control.saveGate;
        const op = operations.get(args.operationId as string)!;
        if (control.conflict) return { status: 'conflict', current_generation: generations[op.field] };
        const result = (BigInt(op.expectedGeneration) + 1n).toString();
        generations[op.field] = result;
        return { status: 'applied', receipt: { ...op, valueDigest: createHash('sha256').update(op.value).digest('hex'), resultGeneration: result, outcome: 'applied' } };
      }
      case 'acknowledge_edit_operation': if (control.ackGate) await control.ackGate; return;
      case 'acknowledge_edit_frontier': return;
      default: return;
    }
  });
  return control;
}
export async function readySyntheticEditor(invoke: ReturnType<typeof vi.fn>, listen: ReturnType<typeof vi.fn>, id = RECORDING_ID) {
  const control = syntheticTransport(invoke, listen);
  await editParticipant.start();
  editorFrontier.adoptIdentity(control.identity(id));
  return control;
}
