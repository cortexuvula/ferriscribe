import assert from 'node:assert/strict';
import { beforeEach, test } from 'node:test';

// Fresh real bridge per case: readiness is document-lifetime state.
globalThis.window = {};
let bridge;
let serial = 0;
beforeEach(async () => { bridge = await import(`./tauri.ts?case=${++serial}`); });

async function ready() {
  const session = await bridge.invoke('begin_edit_session');
  await bridge.invoke('ready_edit_frontier', { sessionId: session.sessionId });
  return session;
}

async function refused(command, args = {}) {
  await assert.rejects(bridge.invoke(command, args), {
    message: 'BLOCKED synthetic harness IPC: ' + command,
  });
  assert.equal(bridge.audit.unknown.at(-1), command);
}

test('draft listing returns a fresh empty successful list and audits the request', async () => {
  const args = { recordingId: bridge.SYNTHETIC_RECORDING_ID, includeResolved: false };
  const drafts = await bridge.invoke('list_generated_drafts', args);
  assert.deepEqual(drafts, []);
  assert.deepEqual(bridge.audit.calls, [{ command: 'list_generated_drafts', args }]);
  assert.deepEqual(bridge.audit.unknown, []);
  assert.notEqual(await bridge.invoke('list_generated_drafts', args), drafts);
});

test('save and edit bookkeeping remain allowed and audited', async () => {
  const commands = ['save_recording_field', 'register_pending_edit', 'clear_pending_edit'];
  for (const command of commands) assert.equal(await bridge.invoke(command), null);
  assert.deepEqual(bridge.audit.calls, commands.map(command => ({ command, args: {} })));
  assert.deepEqual(bridge.audit.unknown, []);
});

test('frontend logging is explicitly allowed but remains audited', async () => {
  const args = { level: 'warn', message: 'Synthetic warning' };
  assert.equal(await bridge.invoke('frontend_log', args), null);
  assert.deepEqual(bridge.audit.calls, [{ command: 'frontend_log', args }]);
  assert.deepEqual(bridge.audit.unknown, []);
});

test('unlisted native commands still throw and remain in the audit', async () => {
  for (const command of ['export_audio', 'register_edit_operation', 'save_edit_operation']) {
    await refused(command);
  }
  assert.deepEqual(bridge.audit.copied, []);
});

test('startup returns coherent UUID identities and all seven decimal generations', async () => {
  const session = await ready();
  const args = { sessionId: session.sessionId, recordingId: bridge.SYNTHETIC_RECORDING_ID };
  const identity = await bridge.invoke('get_edit_content_identities', args);
  const uuid = /^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
  assert.deepEqual(Object.keys(session).sort(), ['appEpoch', 'sessionId']);
  assert.deepEqual(Object.keys(identity).sort(), ['appEpoch', 'generations', 'incarnation', 'recordingId', 'sessionId']);
  for (const key of ['appEpoch', 'sessionId', 'recordingId', 'incarnation']) assert.match(identity[key], uuid);
  assert.equal(identity.appEpoch, session.appEpoch);
  assert.equal(identity.sessionId, session.sessionId);
  assert.equal(identity.recordingId, bridge.SYNTHETIC_RECORDING_ID);
  assert.deepEqual(identity.generations, {
    transcript: '1', soap_note: '0', referral: '0', letter: '0',
    peer_discussion: '0', chat: '0', synopsis: '0',
  });
  identity.generations.transcript = '999';
  assert.equal((await bridge.invoke('get_edit_content_identities', args)).generations.transcript, '1');
  assert.deepEqual(bridge.audit.unknown, []);
});

test('startup refuses caller-controlled session fields and out-of-order readiness', async () => {
  await refused('ready_edit_frontier', { sessionId: 'unissued' });
  await refused('begin_edit_session', { appEpoch: 'caller-controlled' });
  const session = await bridge.invoke('begin_edit_session');
  await refused('ready_edit_frontier', { sessionId: 'wrong-session' });
  await refused('ready_edit_frontier', { sessionId: session.sessionId, extra: true });
  await refused('get_edit_content_identities', { sessionId: session.sessionId, recordingId: bridge.SYNTHETIC_RECORDING_ID });
});

test('identity fixture refuses wrong session, recording and extra argument keys', async () => {
  const session = await ready();
  const args = { sessionId: session.sessionId, recordingId: bridge.SYNTHETIC_RECORDING_ID };
  await refused('get_edit_content_identities', { ...args, sessionId: 'wrong-session' });
  await refused('get_edit_content_identities', { ...args, recordingId: 'synthetic-gate-record' });
  await refused('get_edit_content_identities', { ...args, extra: true });
});
