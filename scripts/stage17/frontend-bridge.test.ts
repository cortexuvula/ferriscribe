// @vitest-environment jsdom
// Executed by the real Rust production-core bridge test, not by a fake backend.
import { expect, it, vi } from 'vitest';
const h = vi.hoisted(() => ({ handlers: new Map<string, (e: any) => void>(), context: null as any, ack: null as Promise<any> | null }));
const url = process.env.STAGE17_BRIDGE_URL!;
async function rpc(path: string, payload?: unknown) {
 const response = await fetch(`${url}/${path}`, payload === undefined ? {} : { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(payload) });
 if (!response.ok) throw new Error(`bridge HTTP ${response.status}`);
 return response.json();
}
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async (name: string, cb: any) => { h.handlers.set(name, cb); return () => h.handlers.delete(name); }) }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn(async (command: string, args: any) => {
 if (command === 'begin_edit_session') return h.context.session;
 if (command === 'ready_edit_frontier') return;
 if (command === 'ack_producer_publish_rendezvous') {
   h.ack = rpc('ack', args); return h.ack;
 }
 throw new Error(`unexpected simulated IPC ${command}`);
}) }));
import { editParticipant } from '../../src/lib/stores/editParticipant';
import { editorFrontier } from '../../src/lib/stores/editorFrontier';
import { editLedger } from '../../src/lib/stores/editLedger.svelte';
it('real frontend ACK -> local debounce/pre-Done attempt -> real Rust commit -> release is one journey', async () => {
 h.context = await rpc('context');
 await editParticipant.start();
 editorFrontier.adoptIdentity(h.context.identity);
 await rpc('start', {});
 const event = await rpc('event');
 h.handlers.get(event.event)!({ payload: event.payload });
 await h.ack;
 const target = { recordingId: h.context.identity.recordingId, incarnation: h.context.identity.incarnation, field: 'soap_note' as const };
 const targetAccepted = editorFrontier.admit(target, 'post ACK local debounce');
 if (targetAccepted) editorFrontier.schedule(target, 'post ACK local debounce');
 const inputAccepted = editorFrontier.admit({ ...target, field: 'transcript' }, 'post ACK pre Done');
 // Always unblock the real DB path, even on the unsafe predecessor. The
 // failure then proves accepted input overlapped an actual applied commit.
 await rpc('continue', { targetAccepted, inputAccepted });
 const result = await rpc('result');
 expect(result.status).toBe('applied');
 expect(targetAccepted, 'ACK seal must refuse input before real commit').toBe(false);
 expect(inputAccepted, 'captured effective inputs must also be sealed').toBe(false);
 const release = await rpc('event');
 expect(release.event).toBe('producer-publish-release');
 h.handlers.get(release.event)!({ payload: release.payload });
 expect(editorFrontier.admit(target, 'legitimate input after commit')).toBe(true);
 expect(editLedger.getLatest(target)).toBe('legitimate input after commit');
 editParticipant.stop(); editorFrontier.resetForTests();
}, 30000);
