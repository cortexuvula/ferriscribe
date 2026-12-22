// @vitest-environment jsdom
/**
 * editParticipant — Stage17 E2 producer publication rendezvous responder
 * (W1/C1).
 *
 * Facts pinned:
 *   - A producer-publish-rendezvous event for a clean frontier is acked
 *     with clean=true by the READY participant holding a session.
 *   - A frontier with unresolved local ledger work (needsAttention) is
 *     acked DIRTY (clean=false) — the backend then retains a draft.
 *   - An UNREADY or frozen participant never acks: the backend's bounded
 *     window classifies silence as uncertain (fail-safe draft retention).
 */
import { describe, it, expect, vi, beforeEach } from 'vitest';
import type { UnlistenFn } from '@tauri-apps/api/event';

type RendezvousPayload = {
  nonce: string;
  recording_id: string;
  incarnation: string;
  field: string;
  input_fields?: string[];
};
let rendezvousHandler: ((event: { payload: RendezvousPayload }) => void) | null = null;
const listenMock = vi.fn(async (eventName: string, handler: unknown) => {
  if (eventName === 'producer-publish-rendezvous') {
    rendezvousHandler = handler as typeof rendezvousHandler;
  }
  return (() => {}) as UnlistenFn;
});

vi.mock('@tauri-apps/api/event', () => ({
  listen: (...args: unknown[]) => listenMock(...(args as [string, unknown])),
}));

const ackMock = vi.fn(async () => true);
vi.mock('../api/generatedDrafts', () => ({
  ackProducerPublishRendezvous: (...args: unknown[]) => ackMock(...(args as [])),
}));

const readyEditFrontier = vi.fn(async () => {});
vi.mock('../api/editOperations', () => ({
  EDIT_FRONTIER_FREEZE_EVENT: 'edit-frontier-freeze',
  EDIT_FRONTIER_RESUME_EVENT: 'edit-frontier-resume',
  readyEditFrontier: (...args: unknown[]) => readyEditFrontier(...(args as [])),
}));

const ensureSession = vi.fn(async () => ({ sessionId: 'sess-1', appEpoch: 'epoch-1' }));
const needsAttention = vi.fn((_target?: { field: string }) => false);
const isFrozen = vi.fn(() => false);
vi.mock('./editLedger.svelte', () => ({
  editLedger: {
    ensureSession: (...args: unknown[]) => ensureSession(...(args as [])),
    needsAttention: (...args: unknown[]) => needsAttention(...(args as [])),
    isFrozen: (...args: unknown[]) => isFrozen(...(args as [])),
    sealPublication: vi.fn(() => true),
    releasePublication: vi.fn(),
    freeze: vi.fn(),
    resume: vi.fn(),
    acknowledgeFrozen: vi.fn(async () => {}),
    frozenAttemptId: vi.fn(() => null),
  },
}));

import { get } from 'svelte/store';
import { editParticipant } from './editParticipant';

function fireRendezvous(field: string, inputFields: string[] = []) {
  if (!rendezvousHandler) throw new Error('rendezvous listener not registered');
  rendezvousHandler({
    payload: {
      nonce: 'nonce-1',
      recording_id: 'rec-1',
      incarnation: 'inc-1',
      field,
      input_fields: inputFields,
    },
  });
}

beforeEach(() => {
  vi.clearAllMocks();
  rendezvousHandler = null;
  needsAttention.mockReturnValue(false);
  isFrozen.mockReturnValue(false);
  ensureSession.mockResolvedValue({ sessionId: 'sess-1', appEpoch: 'epoch-1' });
});

describe('editParticipant rendezvous responder', () => {
  it('acks clean=true from a ready participant with a clean frontier', async () => {
    await editParticipant.start();
    fireRendezvous('soap_note', ['transcript']);
    await vi.waitFor(() => expect(ackMock).toHaveBeenCalledTimes(1));
    expect(ackMock).toHaveBeenCalledWith('nonce-1', 'sess-1', true, false);
  });

  it('acks DIRTY (clean=false) when the target field needs attention', async () => {
    await editParticipant.start();
    needsAttention.mockReturnValue(true);
    fireRendezvous('soap_note');
    await vi.waitFor(() => expect(ackMock).toHaveBeenCalledTimes(1));
    expect(ackMock).toHaveBeenCalledWith('nonce-1', 'sess-1', false, true);
  });

  it('acks DIRTY when an input field needs attention (input_modified guard)', async () => {
    await editParticipant.start();
    needsAttention.mockImplementation(
      (target?: { field: string }) => target?.field === 'transcript',
    );
    fireRendezvous('soap_note', ['transcript']);
    await vi.waitFor(() => expect(ackMock).toHaveBeenCalledTimes(1));
    expect(ackMock).toHaveBeenCalledWith('nonce-1', 'sess-1', false, true);
  });

  it('never acks while unready (backend classifies silence as uncertain)', async () => {
    // start() begins (listeners registered) but readiness never lands: the
    // frontier-ready call rejects, leaving the participant unready with a
    // live rendezvous listener — it must stay silent.
    readyEditFrontier.mockRejectedValueOnce(new Error('not ready'));
    await editParticipant.start().catch(() => {});
    fireRendezvous('soap_note');
    await new Promise((r) => setTimeout(r, 20));
    expect(ackMock).not.toHaveBeenCalled();
    editParticipant.stop();
  });

  it('never acks while frozen (closing = uncertain, fail-safe)', async () => {
    await editParticipant.start();
    isFrozen.mockReturnValue(true);
    fireRendezvous('soap_note');
    await new Promise((r) => setTimeout(r, 20));
    expect(ackMock).not.toHaveBeenCalled();
  });

  it('stops acking after stop() (stale listener is removed)', async () => {
    await editParticipant.start();
    editParticipant.stop();
    fireRendezvous('soap_note');
    await new Promise((r) => setTimeout(r, 20));
    expect(ackMock).not.toHaveBeenCalled();
  });

  it('tracks failed flag cleanly and surfaces plain clinical messages without protocol jargon', async () => {
    editParticipant.stop();
    expect(get(editParticipant)).toEqual({ ready: false, failed: false, message: '' });

    readyEditFrontier.mockRejectedValueOnce(new Error('boom'));
    await editParticipant.start().catch(() => {});
    const errState = get(editParticipant);
    expect(errState.ready).toBe(false);
    expect(errState.failed).toBe(true);
    expect(errState.message).not.toMatch(/reconciled\/retired|predecessors|participation/i);
    expect(errState.message).toContain('drafts are safe');

    await editParticipant.start();
    expect(get(editParticipant)).toEqual({ ready: true, failed: false, message: '' });
    editParticipant.stop();
  });
});
