import assert from 'node:assert/strict';
import { beforeEach, test } from 'node:test';

// Import the real synthetic bridge, not a replacement implementation.
globalThis.window = {};
const { audit, invoke } = await import('./tauri.ts');

beforeEach(() => {
  audit.calls.length = 0;
  audit.copied.length = 0;
  audit.unknown.length = 0;
});

test('draft listing returns a fresh empty successful list and audits the request', async () => {
  const args = { recordingId: 'synthetic-gate-record', includeResolved: false };
  const drafts = await invoke('list_generated_drafts', args);
  assert.deepEqual(drafts, []);
  assert.deepEqual(audit.calls, [{ command: 'list_generated_drafts', args }]);
  assert.deepEqual(audit.unknown, []);
  assert.notEqual(await invoke('list_generated_drafts', args), drafts);
});

test('save and edit bookkeeping remain allowed and audited', async () => {
  const commands = ['save_recording_field', 'register_pending_edit', 'clear_pending_edit'];
  for (const command of commands) assert.equal(await invoke(command), null);
  assert.deepEqual(audit.calls, commands.map(command => ({ command, args: {} })));
  assert.deepEqual(audit.unknown, []);
});

test('frontend warnings remain unknown so unexpected failures cannot pass the layout gate', async () => {
  const args = { level: 'warn', message: 'Synthetic warning' };
  await assert.rejects(invoke('frontend_log', args), {
    message: 'BLOCKED synthetic harness IPC: frontend_log',
  });
  assert.deepEqual(audit.calls, [{ command: 'frontend_log', args }]);
  assert.deepEqual(audit.unknown, ['frontend_log']);
});

test('unlisted native commands still throw and remain in the audit', async () => {
  await assert.rejects(invoke('export_audio'), {
    message: 'BLOCKED synthetic harness IPC: export_audio',
  });
  assert.deepEqual(audit.calls, [{ command: 'export_audio', args: {} }]);
  assert.deepEqual(audit.unknown, ['export_audio']);
  assert.deepEqual(audit.copied, []);
});
