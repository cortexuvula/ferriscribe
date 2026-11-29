// @vitest-environment jsdom
// Transport only is simulated; the caller is a real Rust publisher and DB.
import { expect, it, vi } from 'vitest';
const h = vi.hoisted(() => ({ handlers: new Map<string, (e: any) => void>(), context: null as any, releaseReady: null as null | (() => void), acknowledgements: 0 }));
const url = process.env.STAGE17_BRIDGE_URL!;
async function rpc(path: string, payload?: unknown) {
 const response = await fetch(`${url}/${path}`, payload === undefined ? {} : { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(payload) });
 if (!response.ok) throw new Error(`bridge HTTP ${response.status}`);
 return response.json();
}
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async (name: string, cb: any) => { h.handlers.set(name, cb); return () => h.handlers.delete(name); }) }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn(async (command: string, args: any) => {
 if (command === 'begin_edit_session') return h.context.session;
 if (command === 'ready_edit_frontier') {
   // Rust sees an active/ready session, while this real participant is still
   // awaiting its readiness response. Its actual responder must stay silent.
   await rpc('ready', {});
   await new Promise<void>(resolve => { h.releaseReady = resolve; });
   return;
 }
 if (command === 'ack_producer_publish_rendezvous') { h.acknowledgements++; return rpc('ack', args); }
 throw new Error(`unexpected simulated IPC ${command}`);
}) }));
import { editParticipant } from '../../src/lib/stores/editParticipant';
import { editorFrontier } from '../../src/lib/stores/editorFrontier';
it('A2993-3 active unready real participant stays silent and real Rust publisher retains full durable body', async () => {
 h.context = await rpc('context');
 const starting = editParticipant.start();
 // Await the actual readiness RPC so there is no timing guess about setup.
 await vi.waitFor(() => expect(h.releaseReady).not.toBeNull());
 expect(editParticipant.isReady()).toBe(false);
 editorFrontier.adoptIdentity(h.context.identity);
 await rpc('start', {});
 const event = await rpc('event');
 expect(event.event).toBe('producer-publish-rendezvous');
 h.handlers.get(event.event)!({ payload: event.payload });
 expect(h.acknowledgements).toBe(0);
 const result = await rpc('result');
 expect(result.outcome).toBe('draft_retained');
 expect(result.reason).toBe('frontier_dirty_or_uncertain');
 expect(result.body).toBe('FULL bridge synthetic generated body');
 expect(result.clinician).toBe('existing clinician SOAP');
 expect(result.unpersisted).toBe(false);
 expect(result.elapsedMs).toBeGreaterThanOrEqual(1000);
 expect(result.elapsedMs).toBeLessThan(10000);
 expect(h.acknowledgements).toBe(0);
 h.releaseReady!(); await starting;
 editParticipant.stop(); editorFrontier.resetForTests();
}, 30000);
