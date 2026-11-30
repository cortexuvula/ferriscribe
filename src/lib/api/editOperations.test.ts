import { describe, it, expect, vi, beforeEach } from 'vitest';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));

import { invoke } from '@tauri-apps/api/core';
import {
  CONTENT_FIELDS,
  beginEditSession,
  registerEditOperation,
  saveEditOperation,
  acknowledgeEditOperation,
  getEditOperationStatus,
  retireEditSession,
  acknowledgeEditFrontier,
  readyEditFrontier,
  getEditContentIdentities,
  isCanonicalDecimalString,
  type EditOperationEnvelope,
} from './editOperations';

const invokeMock = vi.mocked(invoke);

const base: EditOperationEnvelope = {
  operationId: '0b9f6d1e-1111-4222-8333-444455556666',
  appEpoch: '1c8d5e2f-7777-4888-9999-aaaabbbbcccc',
  sessionId: '2d9e6f3a-1234-4567-890a-bcdef0123456',
  recordingId: '3eaf704b-2345-4678-901b-cdef01234567',
  incarnation: '4fbf815c-3456-4789-ab2c-ef0123456789',
  field: 'transcript',
  sequence: '1',
  expectedGeneration: '0',
  value: 'Patient reports fatigue.',
};

function env(overrides: Partial<EditOperationEnvelope>): EditOperationEnvelope {
  return { ...base, ...overrides };
}

beforeEach(() => {
  invokeMock.mockReset();
  invokeMock.mockResolvedValue(undefined);
});

describe('editOperations wire shapes (Stage15 E1b bridge, camelCase)', () => {
  it('beginEditSession invokes begin_edit_session with no args and returns epoch+session', async () => {
    invokeMock.mockResolvedValue({
      sessionId: 'sess-1',
      appEpoch: 'epoch-1',
    });
    await expect(beginEditSession()).resolves.toEqual({
      sessionId: 'sess-1',
      appEpoch: 'epoch-1',
    });
    expect(invokeMock).toHaveBeenCalledWith('begin_edit_session');
  });

  it('registerEditOperation sends the exact camelCase envelope', async () => {
    invokeMock.mockResolvedValue({
      status: 'accepted',
      duplicate: false,
      operationId: base.operationId,
      appEpoch: base.appEpoch,
      sessionId: base.sessionId,
      recordingId: base.recordingId,
      incarnation: base.incarnation,
      field: 'transcript',
      sequence: '1',
    });
    await registerEditOperation(base);
    expect(invokeMock).toHaveBeenCalledWith('register_edit_operation', { payload: base });
  });

  it('saveEditOperation passes operationId', async () => {
    invokeMock.mockResolvedValue({ status: 'refused', reason: 'nope' });
    await saveEditOperation(base.operationId);
    expect(invokeMock).toHaveBeenCalledWith('save_edit_operation', {
      operationId: base.operationId,
    });
  });

  it('acknowledgeEditOperation sends the exact envelope', async () => {
    await acknowledgeEditOperation(base);
    expect(invokeMock).toHaveBeenCalledWith('acknowledge_edit_operation', { payload: base });
  });

  it('getEditOperationStatus passes sessionId + operationId', async () => {
    invokeMock.mockResolvedValue({ status: 'pending' });
    await getEditOperationStatus(base.sessionId, base.operationId);
    expect(invokeMock).toHaveBeenCalledWith('get_edit_operation_status', {
      sessionId: base.sessionId,
      operationId: base.operationId,
    });
  });

  it('retireEditSession passes sessionId', async () => {
    await retireEditSession(base.sessionId);
    expect(invokeMock).toHaveBeenCalledWith('retire_edit_session', {
      sessionId: base.sessionId,
    });
  });

  it('acknowledgeEditFrontier passes the closing attempt UUID (backend node follows)', async () => {
    await acknowledgeEditFrontier('attempt-uuid-1');
    expect(invokeMock).toHaveBeenCalledWith('acknowledge_edit_frontier', {
      attempt: 'attempt-uuid-1',
    });
  });

  it('CONTENT_FIELDS is the closed seven-field vocabulary', () => {
    expect([...CONTENT_FIELDS]).toEqual([
      'transcript',
      'soap_note',
      'referral',
      'letter',
      'peer_discussion',
      'chat',
      'synopsis',
    ]);
  });
});

describe('authenticated identity and readiness wire', () => {
  it('readiness sends only backend-issued session; identity read preserves zero and decimal precision', async () => {
    await readyEditFrontier(base.sessionId);
    expect(invokeMock).toHaveBeenCalledWith('ready_edit_frontier', { sessionId: base.sessionId });
    const snapshot = { appEpoch: base.appEpoch, sessionId: base.sessionId, recordingId: base.recordingId, incarnation: base.incarnation,
      generations: Object.fromEntries(CONTENT_FIELDS.map((f) => [f, f === 'chat' ? '9007199254740993' : '0'])) };
    invokeMock.mockResolvedValue(snapshot);
    expect(await getEditContentIdentities(base, base.recordingId)).toEqual(snapshot);
    expect(invokeMock).toHaveBeenLastCalledWith('get_edit_content_identities', { sessionId: base.sessionId, recordingId: base.recordingId });
  });
  it('rejects foreign/malformed/incomplete identities rather than inventing or rebasing', async () => {
    const good = { appEpoch: base.appEpoch, sessionId: base.sessionId, recordingId: base.recordingId, incarnation: base.incarnation,
      generations: Object.fromEntries(CONTENT_FIELDS.map((f) => [f, '0'])) };
    for (const bad of [ { ...good, sessionId: base.operationId }, { ...good, appEpoch: base.operationId },
      { ...good, recordingId: base.operationId }, { ...good, incarnation: 'fabricated' },
      { ...good, generations: { ...good.generations, chat: '00' } },
      { ...good, generations: { ...good.generations, chat: '9223372036854775808' } },
      { ...good, generations: { transcript: '0' } } ]) {
      invokeMock.mockResolvedValue(bad);
      await expect(getEditContentIdentities(base, base.recordingId)).rejects.toThrow(/mismatch|malformed/);
    }
  });
});

describe('decimal-string wire discipline (S16-6)', () => {
  it('passes JS-precision-boundary and i64::MAX strings through verbatim', async () => {
    invokeMock.mockResolvedValue({ status: 'accepted', duplicate: false });
    const e = env({ sequence: '9007199254740993', expectedGeneration: '9223372036854775807' });
    await registerEditOperation(e);
    expect(invokeMock).toHaveBeenCalledWith('register_edit_operation', { payload: e });
    expect((invokeMock.mock.calls[0][1] as { payload: EditOperationEnvelope }).payload).toMatchObject({
      sequence: '9007199254740993',
      expectedGeneration: '9223372036854775807',
    });
  });

  it('refuses non-canonical decimals client-side without invoking', async () => {
    for (const bad of [
      '0',
      '01',
      '-1',
      '1.5',
      '1e3',
      '+1',
      ' 1',
      '',
      '9223372036854775808',
      '0x10',
      '١٢٣',
    ]) {
      expect(() => registerEditOperation(env({ sequence: bad }))).toThrow(/sequence/i);
    }
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it('refuses a malformed expectedGeneration without invoking', async () => {
    expect(() => registerEditOperation(env({ expectedGeneration: '02' }))).toThrow(
      /expectedGeneration/i,
    );
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it('isCanonicalDecimalString accepts canonical 1..i64::MAX only', () => {
    expect(isCanonicalDecimalString('1')).toBe(true);
    expect(isCanonicalDecimalString('9223372036854775807')).toBe(true);
    expect(isCanonicalDecimalString('0')).toBe(false);
    expect(isCanonicalDecimalString('00')).toBe(false);
    expect(isCanonicalDecimalString('9223372036854775808')).toBe(false);
    expect(isCanonicalDecimalString(42 as unknown as string)).toBe(false);
    expect(isCanonicalDecimalString(null as unknown as string)).toBe(false);
  });

  it('refuses unknown field / empty identity without invoking', async () => {
    expect(() => registerEditOperation(env({ field: 'diagnosis' as never }))).toThrow(/field/i);
    expect(() => registerEditOperation(env({ sessionId: '' }))).toThrow(/sessionId/i);
    expect(() => acknowledgeEditOperation(env({ operationId: '' }))).toThrow(/operationId/i);
    expect(invokeMock).not.toHaveBeenCalled();
  });
});
