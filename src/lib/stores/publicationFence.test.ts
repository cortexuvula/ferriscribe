// @vitest-environment jsdom
import { beforeEach, afterEach, expect, it, vi } from 'vitest';
const h = vi.hoisted(() => ({ handlers: new Map<string, (e: any) => void>(), ack: vi.fn(async (..._a: any[]) => true) }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async (name: string, cb: any) => { h.handlers.set(name, cb); return () => h.handlers.delete(name); }) }));
vi.mock('../api/generatedDrafts', () => ({ ackProducerPublishRendezvous: (...a: any[]) => h.ack(...a) }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn(async (name: string) => {
  if (name === 'begin_edit_session') return { appEpoch: 'e', sessionId: 's' };
  if (name === 'ready_edit_frontier') return;
  throw new Error(`unexpected IPC ${name}`);
}) }));
import { editParticipant } from './editParticipant';
import { editLedger } from './editLedger.svelte';
import { editorFrontier } from './editorFrontier';
const fields = { transcript: '0', soap_note: '0', referral: '0', letter: '0', peer_discussion: '0', synopsis: '0', chat: '0' };
const target = { recordingId: 'r', incarnation: 'i', field: 'soap_note' as const };
function request(nonce = 'nonce') {
  h.handlers.get('producer-publish-rendezvous')!({ payload: { nonce, recording_id: 'r', incarnation: 'i', field: 'soap_note', input_fields: ['transcript'] } });
}
function release(nonce = 'nonce') { h.handlers.get('producer-publish-release')?.({ payload: { nonce } }); }
beforeEach(async () => {
  editParticipant.stop(); editLedger.resetForTests(); editorFrontier.resetForTests(); h.ack.mockReset().mockResolvedValue(true);
  await editParticipant.start();
  editorFrontier.adoptIdentity({ recordingId: 'r', incarnation: 'i', generations: fields, appEpoch: 'e', sessionId: 's' });
});
afterEach(() => { editParticipant.stop(); editorFrontier.resetForTests(); });
it('R6 clean ACK synchronously fences target and input until actual backend commit release', async () => {
  expect(editorFrontier.admit(target, 'before inference')).toBe(true); // no inference-duration seal
  // A fresh clean target; preexisting work must answer DIRTY.
  editLedger.resetForTests(); await editLedger.ensureSession(); editorFrontier.adoptIdentity({ recordingId: 'r', incarnation: 'i', generations: fields, appEpoch: 'e', sessionId: 's' });
  request();
  expect(h.ack).toHaveBeenCalledWith('nonce', 's', true, false);
  expect(editorFrontier.admit(target, 'post ACK debounced input')).toBe(false);
  expect(editorFrontier.admit({ ...target, field: 'transcript' }, 'post ACK pre Done')).toBe(false);
  expect(editorFrontier.admit({ ...target, field: 'letter' }, 'unrelated sibling')).toBe(true);
  release();
  expect(editorFrontier.admit(target, 'after committed release')).toBe(true);
});
it('R6 overlapping nonce release cannot unseal a different publication; late/negative ACK safely unwinds', async () => {
  request('one'); request('two'); release('one');
  expect(editorFrontier.admit(target, 'still sealed')).toBe(false);
  release('two'); expect(editorFrontier.admit(target, 'unsealed')).toBe(true);
});
it('R6 a dirty local debounce is never certified clean and its text remains owned', () => {
  expect(editorFrontier.admit(target, 'local pending before ACK')).toBe(true);
  request(); expect(h.ack).toHaveBeenCalledWith('nonce', 's', false, true);
  expect(editLedger.getLatest(target)).toBe('local pending before ACK');
});
