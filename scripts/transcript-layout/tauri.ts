// All native imports resolve here. Unexpected commands fail the gate.
import type { EditContentIdentities, EditSessionInfo } from '../../src/lib/api/editOperations';

export const SYNTHETIC_RECORDING_ID = '44444444-4444-4444-8444-444444444444';
const session: EditSessionInfo = {
  appEpoch: '11111111-1111-4111-8111-111111111111',
  sessionId: '22222222-2222-4222-8222-222222222222',
};
let sessionIssued = false;
let frontierReady = false;
const hasKeys = (args: Record<string, unknown>, keys: string[]) =>
  Object.keys(args).length === keys.length && keys.every(key => Object.hasOwn(args, key));
export const audit = {
  calls: [] as Record<string, unknown>[],
  copied: [] as string[],
  unknown: [] as string[],
};
Object.assign(window, { audit });
export async function invoke(command: string, args: Record<string, unknown> = {}) {
  audit.calls.push({ command, args });
  // The real draft-list command returns an array; no drafts means no banner.
  if (command === 'list_generated_drafts') return [];
  // Logging is inert and audited; it is not permission for any native action.
  if (command === 'frontend_log') return null;
  // Exact synthetic startup/read scope. No save-operation or wildcard fixture.
  if (command === 'begin_edit_session' && hasKeys(args, [])) {
    sessionIssued = true;
    return { ...session };
  }
  if (command === 'ready_edit_frontier' && sessionIssued &&
      hasKeys(args, ['sessionId']) && args.sessionId === session.sessionId) {
    frontierReady = true;
    return null;
  }
  if (command === 'get_edit_content_identities' && frontierReady &&
      hasKeys(args, ['sessionId', 'recordingId']) &&
      args.sessionId === session.sessionId && args.recordingId === SYNTHETIC_RECORDING_ID) {
    return {
      ...session, recordingId: SYNTHETIC_RECORDING_ID,
      incarnation: '33333333-3333-4333-8333-333333333333',
      generations: {
        transcript: '1', soap_note: '0', referral: '0', letter: '0',
        peer_discussion: '0', chat: '0', synopsis: '0',
      },
    } satisfies EditContentIdentities;
  }
  if (['save_recording_field', 'register_pending_edit', 'clear_pending_edit'].includes(command)) return null;
  audit.unknown.push(command);
  throw new Error('BLOCKED synthetic harness IPC: ' + command);
}
export async function listen(event: string) {
  audit.calls.push({ command: 'listen', event });
  return () => {};
}
export async function writeText(text: string) { audit.copied.push(text); }
export async function readText() { throw new Error('NO CLIPBOARD READ'); }
export function convertFileSrc() { throw new Error('NO AUDIO ACCESS'); }
export async function open() {
  audit.unknown.push('native-action');
  throw new Error('NO NATIVE ACTION');
}
export const save = open;
export const openUrl = open;
export const revealItemInDir = open;
export const check = open;
export const relaunch = open;
export function getCurrentWebview() { return { onDragDropEvent: async () => () => {} }; }
export function getCurrentWindow() { return { listen, onFocusChanged: async () => () => {} }; }
