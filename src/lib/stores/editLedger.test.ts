import { createHash } from 'node:crypto';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));

import { invoke } from '@tauri-apps/api/core';
import { editLedger } from './editLedger.svelte';
import { editorFrontier } from './editorFrontier';
import type { ContentField, EditReceiptWire } from '../api/editOperations';

const invokeMock = vi.mocked(invoke);

// ── Deterministic in-memory coordinator simulator (synthetic; NOT native IPC) ──
// Models the Stage15 E1b semantics the ledger must live with: sequence
// fencing (stale), identity conflicts, atomic apply with generation
// advance, exact replay of an already-committed operation, deferred or
// lost IPC responses, retryable transaction failure, and acknowledgment.

type SimEnvelope = {
  operationId: string;
  appEpoch: string;
  sessionId: string;
  recordingId: string;
  incarnation: string;
  field: string;
  sequence: string;
  expectedGeneration: string;
  value: string;
};

type SimOp = { envelope: SimEnvelope; applied?: EditReceiptWire; acked?: boolean };

const IDS = {
  appEpoch: '11111111-1111-4111-8111-111111111111',
  sessionId: '22222222-2222-4222-8222-222222222222',
};

const SIM = {
  targets: new Map<string, { generation: bigint; ops: Map<string, SimOp>; highwater: bigint }>(),
  saveBehavior: new Map<string, 'never-resolve' | 'defer'>(),
  failSaveOnce: new Set<string>(),
  deferred: new Map<string, () => void>(),
  externalBump: new Map<string, bigint>(),

  reset() {
    this.targets.clear();
    this.saveBehavior.clear();
    this.failSaveOnce.clear();
    this.deferred.clear();
    this.externalBump.clear();
  },
  target(recordingId: string, field: string) {
    const k = `${recordingId}|${field}`;
    let t = this.targets.get(k);
    if (!t) {
      t = { generation: 0n, ops: new Map(), highwater: 0n };
      this.targets.set(k, t);
    }
    return t;
  },
  findOp(opId: string): SimOp | undefined {
    for (const t of SIM.targets.values()) {
      const o = t.ops.get(opId);
      if (o) return o;
    }
    return undefined;
  },
};

function receiptFor(op: SimOp): EditReceiptWire {
  const e = op.envelope;
  const result = BigInt(e.expectedGeneration) + 1n;
  return {
    operationId: e.operationId,
    appEpoch: e.appEpoch,
    sessionId: e.sessionId,
    recordingId: e.recordingId,
    incarnation: e.incarnation,
    field: e.field as EditReceiptWire['field'],
    sequence: e.sequence,
    valueDigest: createHash('sha256').update(e.value, 'utf8').digest('hex'),
    expectedGeneration: e.expectedGeneration,
    resultGeneration: result.toString(),
    outcome: 'applied',
  };
}

type InvokeImpl = (cmd: string, args?: unknown) => Promise<unknown>;

let failAckOpIds = new Set<string>();

/** Install the simulator on the invoke mock. */
function installSim() {
  invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
    switch (cmd) {
      case 'acknowledge_edit_frontier': return undefined;
      case 'begin_edit_session':
        return { sessionId: IDS.sessionId, appEpoch: IDS.appEpoch };
      case 'register_edit_operation': {
        const e = (args as { payload: SimEnvelope }).payload;
        const t = SIM.target(e.recordingId, e.field);
        if (t.ops.size === 0) t.generation = BigInt(e.expectedGeneration);
        const existing = t.ops.get(e.operationId);
        if (existing) {
          const duplicate =
            existing.envelope.value === e.value &&
            existing.envelope.expectedGeneration === e.expectedGeneration;
          if (!duplicate) throw new Error('same op id, different envelope');
          return { status: 'accepted', duplicate: true, ...existing.envelope };
        }
        const seq = BigInt(e.sequence);
        if (seq < t.highwater) {
          return { status: 'stale', highwater: t.highwater.toString(), ...e };
        }
        t.highwater = seq;
        t.ops.set(e.operationId, { envelope: e });
        return { status: 'accepted', duplicate: false, ...e };
      }
      case 'save_edit_operation': {
        const opId = (args as { operationId: string }).operationId;
        const behavior = SIM.saveBehavior.get(opId);
        if (behavior === 'never-resolve') return new Promise<never>(() => {});
        const found = SIM.findOp(opId);
        if (!found) throw new Error('unregistered operation');
        if (found.applied) return { status: 'replayed', receipt: found.applied };
        if (SIM.failSaveOnce.has(opId)) {
          SIM.failSaveOnce.delete(opId);
          return { status: 'failed', reason: 'tx rolled back', retryable: true };
        }
        const t = SIM.target(found.envelope.recordingId, found.envelope.field);
        const bumpKey = `${found.envelope.recordingId}|${found.envelope.field}`;
        const bump = SIM.externalBump.get(bumpKey);
        if (bump !== undefined) {
          SIM.externalBump.delete(bumpKey);
          t.generation = bump;
        }
        if (t.generation !== BigInt(found.envelope.expectedGeneration)) {
          return { status: 'conflict', current_generation: t.generation.toString() };
        }
        if (t.highwater > BigInt(found.envelope.sequence)) {
          return { status: 'stale', highwater: t.highwater.toString() };
        }
        const receipt = receiptFor(found);
        found.applied = receipt;
        t.generation = BigInt(receipt.resultGeneration);
        if (behavior === 'defer') {
          return new Promise((resolve) => {
            SIM.deferred.set(opId, () => resolve({ status: 'applied', receipt }));
          });
        }
        return { status: 'applied', receipt };
      }
      case 'acknowledge_edit_operation': {
        const ackOpId = (args as { payload: SimEnvelope }).payload.operationId;
        const found = SIM.findOp(ackOpId);
        if (!found?.applied) throw new Error('cannot acknowledge unapplied op');
        if (failAckOpIds.has(ackOpId)) {
          failAckOpIds.delete(ackOpId);
          throw new Error('ack transport lost');
        }
        found.acked = true;
        return undefined;
      }
      default:
        throw new Error(`sim: unexpected command ${cmd}`);
    }
  });
}

const TARGET_A = {
  recordingId: '33333333-3333-4333-8333-333333333333',
  incarnation: '44444444-4444-4444-8444-444444444444',
  field: 'transcript' as const,
};
const TARGET_B = {
  recordingId: '33333333-3333-4333-8333-333333333333',
  incarnation: '44444444-4444-4444-8444-444444444444',
  field: 'soap_note' as const,
};
const TARGET_OTHER_RECORDING = {
  recordingId: '55555555-5555-4555-8555-555555555555',
  incarnation: '66666666-6666-4666-8666-666666666666',
  field: 'transcript' as const,
};

beforeEach(() => {
  invokeMock.mockReset();
  installSim();
  SIM.reset();
  failAckOpIds = new Set();
  editLedger.resetForTests();
});

afterEach(() => {
  vi.useRealTimers();
});

async function bootAndEnsure(
  target: { recordingId: string; incarnation: string; field: ContentField } = TARGET_A,
  generation = '0',
) {
  const session = await editLedger.ensureSession();
  editLedger.ensureTarget({
    sessionId: session.sessionId,
    recordingId: target.recordingId,
    incarnation: target.incarnation,
    field: target.field,
    baseGeneration: generation,
  });
  return session;
}

function registeredPayloads(): Record<string, string>[] {
  return invokeMock.mock.calls
    .filter((c) => c[0] === 'register_edit_operation')
    .map((c) => (c[1] as { payload: Record<string, string> }).payload);
}

describe('S16-1 synchronous admission (pre-await, pre-debounce)', () => {
  it('accepts a typed value into memory synchronously, even with invoke never resolving', async () => {
    await bootAndEnsure();
    invokeMock.mockImplementation(async () => new Promise<never>(() => {}));
    // No await anywhere: the keystroke lands in the ledger before any
    // debounce, registration, or network await could have run.
    const token = editLedger.acceptInput(TARGET_A, 'Fa');
    expect(editLedger.getLatest(TARGET_A)).toBe('Fa');
    expect(typeof token).toBe('number');
    expect(editLedger.isSaved(TARGET_A)).toBe(false);
  });

  it('admits transcript draft typing before Done (draft retained, not dispatched)', async () => {
    await bootAndEnsure();
    editLedger.acceptInput(TARGET_A, 'draft sentence one');
    editLedger.acceptInput(TARGET_A, 'draft sentence one two');
    expect(editLedger.getLatest(TARGET_A)).toBe('draft sentence one two');
    // Admission alone dispatches nothing.
    const calls = invokeMock.mock.calls.filter(
      (c) => c[0] === 'register_edit_operation' || c[0] === 'save_edit_operation',
    );
    expect(calls).toHaveLength(0);
  });
});

describe('S16-2 retention across unmount / selection switch / failures', () => {
  it('retains the latest value after simulated component unmount (module-level ledger)', async () => {
    await bootAndEnsure();
    editLedger.acceptInput(TARGET_A, 'kept text');
    // The ledger is outside component lifetime: it intentionally exposes
    // no teardown/clear path that a component could invoke on unmount.
    expect('teardownTarget' in editLedger).toBe(false);
    expect(editLedger.getLatest(TARGET_A)).toBe('kept text');
  });

  it('never applies another recording result on selection switch', async () => {
    await bootAndEnsure(TARGET_A);
    await bootAndEnsure(TARGET_OTHER_RECORDING);
    editLedger.acceptInput(TARGET_A, 'A text');
    editLedger.acceptInput(TARGET_OTHER_RECORDING, 'other text');
    await editLedger.commit(TARGET_OTHER_RECORDING, 'other text');
    await vi.waitFor(() =>
      expect(editLedger.isSaved(TARGET_OTHER_RECORDING)).toBe(true),
    );
    // The other recording's durable result did not leak into TARGET_A.
    expect(editLedger.getLatest(TARGET_A)).toBe('A text');
    expect(editLedger.isSaved(TARGET_A)).toBe(false);
  });

  it('retains value when registration rejects (rejection surfaced, never swallowed)', async () => {
    await bootAndEnsure();
    editLedger.acceptInput(TARGET_A, 'will fail to register');
    const impl = invokeMock.getMockImplementation() as InvokeImpl;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === 'register_edit_operation') throw new Error('IPC gone');
      return impl(cmd, undefined);
    });
    const commitP = editLedger.commit(TARGET_A, 'will fail to register');
    const opId1 = editLedger.currentOperationId(TARGET_A);
    await commitP;
    expect(editLedger.getLatest(TARGET_A)).toBe('will fail to register');
    expect(editLedger.isSaved(TARGET_A)).toBe(false);
    expect(editLedger.opState(TARGET_A, opId1!)).toBe('registration-failed');
    expect(editLedger.needsAttention(TARGET_A)).toBe(true);
  });

  it('retains value when save fails retryably, and retrySave recovers with the same op', async () => {
    await bootAndEnsure();
    editLedger.acceptInput(TARGET_A, 'save will fail');
    const commitP = editLedger.commit(TARGET_A, 'save will fail');
    const opId = editLedger.currentOperationId(TARGET_A);
    SIM.failSaveOnce.add(opId!);
    await commitP;
    expect(editLedger.getLatest(TARGET_A)).toBe('save will fail');
    expect(editLedger.isSaved(TARGET_A)).toBe(false);
    expect(editLedger.opState(TARGET_A, opId!)).toBe('failed');
    expect(editLedger.needsAttention(TARGET_A)).toBe(true);
    await editLedger.retrySave(TARGET_A, opId!);
    expect(editLedger.isSaved(TARGET_A)).toBe(true);
  });
});

describe('A/B: newer input wins at delivery time (dirty-frontier tokens)', () => {
  it('a save ack for A delivered after the user typed B never shows Saved nor overwrites B', async () => {
    await bootAndEnsure();
    editLedger.acceptInput(TARGET_A, 'A');
    const commitP = editLedger.commit(TARGET_A, 'A');
    const aOpId = editLedger.currentOperationId(TARGET_A);
    SIM.saveBehavior.set(aOpId!, 'defer');
    // The save invoke runs only after register resolves (a microtask
    // later) — wait until its response is parked in the simulator.
    await vi.waitFor(() => expect(SIM.deferred.has(aOpId!)).toBe(true));
    // User keeps typing before A's save response is delivered:
    editLedger.acceptInput(TARGET_A, 'AB');
    SIM.deferred.get(aOpId!)!();
    await commitP;
    expect(editLedger.getLatest(TARGET_A)).toBe('AB');
    expect(editLedger.isSaved(TARGET_A)).toBe(false);
    // The older inflight op is retained in history, not dropped:
    expect(editLedger.opState(TARGET_A, aOpId!)).toBe('acknowledged');
    expect(editLedger.operationIds(TARGET_A)).toContain(aOpId!);
  });

  it('committing B after A saves both in sequential lineage without conflict', async () => {
    await bootAndEnsure();
    editLedger.acceptInput(TARGET_A, 'A');
    await editLedger.commit(TARGET_A, 'A');
    expect(editLedger.isSaved(TARGET_A)).toBe(true);
    editLedger.acceptInput(TARGET_A, 'AB');
    await editLedger.commit(TARGET_A, 'AB');
    expect(editLedger.isSaved(TARGET_A)).toBe(true);
    const ids = editLedger.operationIds(TARGET_A);
    expect(new Set(ids).size).toBe(2);
    // Second op chains on the first receipt's resulting generation.
    const payloads = registeredPayloads();
    expect(payloads[1].expectedGeneration).toBe('1');
    expect(payloads[1].sequence).toBe('2');
  });
});

describe('ABA: the frontier is a token, not value equality', () => {
  it('a deferred ack for A is not Saved even after the user retyped the same text', async () => {
    await bootAndEnsure();
    editLedger.acceptInput(TARGET_A, 'X');
    const commitP = editLedger.commit(TARGET_A, 'X');
    const aOpId = editLedger.currentOperationId(TARGET_A);
    SIM.saveBehavior.set(aOpId!, 'defer');
    await vi.waitFor(() => expect(SIM.deferred.has(aOpId!)).toBe(true));
    editLedger.acceptInput(TARGET_A, 'XY');
    editLedger.acceptInput(TARGET_A, 'X'); // same text as A, new frontier
    SIM.deferred.get(aOpId!)!();
    await commitP;
    expect(editLedger.getLatest(TARGET_A)).toBe('X');
    expect(editLedger.isSaved(TARGET_A)).toBe(false);
    // An explicit new commit (new op id) is required to become Saved.
    await editLedger.commit(TARGET_A, 'X');
    expect(editLedger.isSaved(TARGET_A)).toBe(true);
    const ids = editLedger.operationIds(TARGET_A);
    expect(new Set(ids).size).toBe(2);
  });
});

describe('deferred acknowledgment: exact receipt + ack, only then Saved', () => {
  it('applied-but-unacknowledged is not Saved; ack rejection stays unsaved and retryable', async () => {
    await bootAndEnsure();
    editLedger.acceptInput(TARGET_A, 'v1');
    const commitP = editLedger.commit(TARGET_A, 'v1');
    const opId = editLedger.currentOperationId(TARGET_A);
    SIM.saveBehavior.set(opId!, 'defer');
    await vi.waitFor(() => expect(SIM.deferred.has(opId!)).toBe(true));
    failAckOpIds.add(opId!);
    SIM.deferred.get(opId!)!();
    await commitP;
    expect(editLedger.opState(TARGET_A, opId!)).toBe('applied');
    expect(editLedger.isSaved(TARGET_A)).toBe(false);
    // Retry the acknowledgment with the exact envelope:
    await editLedger.retryAcknowledge(TARGET_A);
    expect(editLedger.opState(TARGET_A, opId!)).toBe('acknowledged');
    expect(editLedger.isSaved(TARGET_A)).toBe(true);
  });
});

describe('loss-retry: lost save response replays the exact receipt', () => {
  it('retry after a lost save response replays and reaches Saved with the original op id', async () => {
    await bootAndEnsure();
    editLedger.acceptInput(TARGET_A, 'lost response');
    const commitP = editLedger.commit(TARGET_A, 'lost response');
    const opId = editLedger.currentOperationId(TARGET_A);
    SIM.saveBehavior.set(opId!, 'never-resolve');
    // The first commit's save will never resolve; the ledger must not
    // block on it (the dangling promise is intentionally left hanging).
    commitP.catch(() => {});
    await vi.waitFor(() => expect(editLedger.opState(TARGET_A, opId!)).toBe('saving'));
    // Retry with the SAME operation id: the backend replays the exact
    // receipt (response loss, not a second write).
    SIM.saveBehavior.delete(opId!);
    await editLedger.retrySave(TARGET_A, opId!);
    expect(editLedger.isSaved(TARGET_A)).toBe(true);
    const saved = editLedger.savedReceipt(TARGET_A);
    expect(saved?.operationId).toBe(opId);
    expect(saved?.valueDigest).toBe(createHash('sha256').update('lost response').digest('hex'));
  });
});

describe('conflict: no silent rebase; explicit refresh + NEW operation', () => {
  it('external generation bump conflicts, retains text, retry needs refresh + new op id', async () => {
    await bootAndEnsure();
    editLedger.acceptInput(TARGET_A, 'my edit');
    const commitP = editLedger.commit(TARGET_A, 'my edit');
    const opId1 = editLedger.currentOperationId(TARGET_A);
    // Another writer bumps the backend generation before our save lands.
    SIM.externalBump.set(`${TARGET_A.recordingId}|${TARGET_A.field}`, 5n);
    await commitP;
    expect(editLedger.isSaved(TARGET_A)).toBe(false);
    expect(editLedger.getLatest(TARGET_A)).toBe('my edit');
    expect(editLedger.opState(TARGET_A, opId1!)).toBe('conflict');
    expect(editLedger.conflictCurrentGeneration(TARGET_A)).toBe('5');
    // Blind retry without refresh refuses to silently rebase:
    await expect(editLedger.retryNew(TARGET_A)).rejects.toThrow(/refresh/i);
    // Coherent explicit refresh, then retry produces a NEW operation id:
    editLedger.refreshGeneration(TARGET_A, '5');
    await editLedger.retryNew(TARGET_A);
    expect(editLedger.isSaved(TARGET_A)).toBe(true);
    const ids = editLedger.operationIds(TARGET_A);
    expect(ids[ids.length - 1]).not.toBe(opId1);
    expect(new Set(ids).size).toBe(2);
    // The original conflicted envelope was never mutated:
    const payloads = registeredPayloads();
    expect(payloads[0].operationId).toBe(opId1);
    expect(payloads[0].expectedGeneration).toBe('0');
    expect(payloads[1].expectedGeneration).toBe('5');
  });
});

describe('multi-target independence', () => {
  it('a conflict on transcript does not block soap_note on the same recording', async () => {
    await bootAndEnsure(TARGET_A);
    editLedger.ensureTarget({
      sessionId: IDS.sessionId,
      recordingId: TARGET_B.recordingId,
      incarnation: TARGET_B.incarnation,
      field: TARGET_B.field,
      baseGeneration: '0',
    });
    editLedger.acceptInput(TARGET_A, 't1');
    editLedger.acceptInput(TARGET_B, 's1');
    const pA = editLedger.commit(TARGET_A, 't1');
    const aOpId = editLedger.currentOperationId(TARGET_A);
    SIM.externalBump.set(`${TARGET_A.recordingId}|${TARGET_A.field}`, 9n);
    const pB = editLedger.commit(TARGET_B, 's1');
    await Promise.all([pA, pB]);
    expect(editLedger.isSaved(TARGET_A)).toBe(false);
    expect(editLedger.isSaved(TARGET_B)).toBe(true);
    expect(editLedger.opState(TARGET_A, aOpId!)).toBe('conflict');
  });
});

describe('precision: canonical decimal strings end to end', () => {
  it('ledger sequences/generations stay canonical decimal strings through the whole pipeline', async () => {
    await bootAndEnsure(TARGET_A, '9007199254740992'); // 2^53 as a generation
    editLedger.acceptInput(TARGET_A, 'precise');
    await editLedger.commit(TARGET_A, 'precise');
    const payloads = registeredPayloads();
    expect(payloads[0].expectedGeneration).toBe('9007199254740992');
    expect(payloads[0].sequence).toBe('1');
    expect(typeof payloads[0].sequence).toBe('string');
    const receipt = editLedger.savedReceipt(TARGET_A);
    expect(receipt?.resultGeneration).toBe('9007199254740993');
    expect(receipt?.sequence).toBe('1');
  });
});

describe('S16-3 no persistence', () => {
  it('writes nothing to storage and a fresh ledger starts empty', async () => {
    await bootAndEnsure();
    editLedger.acceptInput(TARGET_A, 'no persistence');
    expect(localStorage.getItem('editLedger')).toBeNull();
    if (typeof sessionStorage !== 'undefined') expect(sessionStorage.length).toBe(0);
    // Non-persistence across "reload": a re-imported module starts empty.
    vi.resetModules();
    vi.doMock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
    const { editLedger: fresh } = await import('./editLedger.svelte');
    expect(fresh.getLatest(TARGET_A)).toBeNull();
    vi.resetModules(); // restore module graph for subsequent tests
  });
});

describe('S16-4 immutable envelopes, new UUID per change', () => {
  it('every commit gets a distinct operation id even for identical values', async () => {
    await bootAndEnsure();
    editLedger.acceptInput(TARGET_A, 'same');
    await editLedger.commit(TARGET_A, 'same');
    editLedger.acceptInput(TARGET_A, 'same ');
    editLedger.acceptInput(TARGET_A, 'same');
    await editLedger.commit(TARGET_A, 'same');
    const ids = editLedger.operationIds(TARGET_A);
    expect(new Set(ids).size).toBe(2);
  });

  it('exposes envelopes as immutable (mutation does not affect history)', async () => {
    await bootAndEnsure();
    editLedger.acceptInput(TARGET_A, 'frozen');
    const commitP = editLedger.commit(TARGET_A, 'frozen');
    const opId = editLedger.currentOperationId(TARGET_A);
    await commitP;
    const env = editLedger.envelopeOf(TARGET_A, opId!);
    expect(() => {
      (env as { value: string }).value = 'tampered';
    }).toThrow();
  });
});

describe('repair1 exact delivery validation and lineage', () => {
  it('savedReceipt follows the current frontier and is null for newer unsaved input', async () => {
    await bootAndEnsure();
    await editLedger.commit(TARGET_A, 'first');
    const first = editLedger.currentOperationId(TARGET_A);
    editLedger.acceptInput(TARGET_A, 'second');
    expect(editLedger.savedReceipt(TARGET_A)).toBeNull();
    await editLedger.commit(TARGET_A, 'second');
    expect(editLedger.savedReceipt(TARGET_A)?.operationId).toBe(editLedger.currentOperationId(TARGET_A));
    expect(editLedger.savedReceipt(TARGET_A)?.operationId).not.toBe(first);
  });

  it('a rejected session can be explicitly retried, without automatic retry', async () => {
    invokeMock.mockRejectedValueOnce(new Error('session unavailable'));
    await expect(editLedger.ensureSession()).rejects.toThrow('session unavailable');
    expect(invokeMock).toHaveBeenCalledTimes(1);
    await expect(editLedger.ensureSession()).resolves.toEqual(IDS);
  });

  for (const key of ['operationId', 'appEpoch', 'sessionId', 'recordingId', 'incarnation', 'field', 'sequence']) {
    it(`rejects a register response with mismatched ${key} before saving`, async () => {
      await bootAndEnsure();
      const real = invokeMock.getMockImplementation()!;
      invokeMock.mockImplementation(async (cmd, args) => {
        const result = await real(cmd, args);
        return cmd === 'register_edit_operation' ? { ...(result as object), [key]: 'wrong' } : result;
      });
      await editLedger.commit(TARGET_A, 'retained');
      expect(editLedger.isSaved(TARGET_A)).toBe(false);
      expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'save_edit_operation')).toBe(false);
      expect(editLedger.getLatest(TARGET_A)).toBe('retained');
    });
  }

  for (const [key, bad] of Object.entries({ operationId: 'wrong', appEpoch: 'wrong', sessionId: 'wrong',
    recordingId: 'wrong', incarnation: 'wrong', field: 'soap_note', sequence: '2',
    expectedGeneration: '1', resultGeneration: '02', valueDigest: '0'.repeat(64), outcome: 'unknown' })) {
    it(`refuses a mismatched receipt ${key} before ack or lineage advance`, async () => {
      await bootAndEnsure();
      const real = invokeMock.getMockImplementation()!;
      invokeMock.mockImplementation(async (cmd, args) => {
        const result = await real(cmd, args);
        return cmd === 'save_edit_operation'
          ? { ...(result as object), receipt: { ...(result as { receipt: EditReceiptWire }).receipt, [key]: bad } }
          : result;
      });
      await editLedger.commit(TARGET_A, 'retained');
      expect(editLedger.isSaved(TARGET_A)).toBe(false);
      expect(editLedger.savedReceipt(TARGET_A)).toBeNull();
      expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'acknowledge_edit_operation')).toBe(false);
      expect(editLedger.getLatest(TARGET_A)).toBe('retained');
      // A new immutable operation must still use the unadvanced base.
      await editLedger.commit(TARGET_A, 'newer');
      expect(registeredPayloads()[1].expectedGeneration).toBe('0');
    });
  }

  it('a late original receipt after replay and newer commit cannot regress the base', async () => {
    await bootAndEnsure();
    const a = editLedger.commit(TARGET_A, 'A');
    const id = editLedger.currentOperationId(TARGET_A)!;
    SIM.saveBehavior.set(id, 'defer');
    await vi.waitFor(() => expect(SIM.deferred.has(id)).toBe(true));
    SIM.saveBehavior.delete(id);
    await editLedger.retrySave(TARGET_A, id);
    await editLedger.commit(TARGET_A, 'B');
    SIM.deferred.get(id)!();
    await a;
    await editLedger.commit(TARGET_A, 'C');
    expect(registeredPayloads()[2].expectedGeneration).toBe('2');
    expect(editLedger.isSaved(TARGET_A)).toBe(true);
    expect(editLedger.getLatest(TARGET_A)).toBe('C');
  });

  it('notifies Svelte-store subscribers on sync admission, asynchronous Saved, freeze and resume', async () => {
    await bootAndEnsure();
    expect(typeof editLedger.subscribe).toBe('function');
    const snapshots: Array<{ value: string | null; saved: boolean; frozen: boolean }> = [];
    const unsubscribe = editLedger.subscribe(() => snapshots.push({
      value: editLedger.getLatest(TARGET_A), saved: editLedger.isSaved(TARGET_A), frozen: editLedger.isFrozen(),
    }));
    editLedger.acceptInput(TARGET_A, 'observable');
    expect(snapshots.at(-1)?.value).toBe('observable');
    await editLedger.commit(TARGET_A, 'observable');
    expect(snapshots.at(-1)?.saved).toBe(true);
    editLedger.freeze('attempt');
    expect(snapshots.at(-1)?.frozen).toBe(true);
    editLedger.resume('attempt');
    expect(snapshots.at(-1)?.frozen).toBe(false);
    unsubscribe();
    const count = snapshots.length;
    editLedger.acceptInput(TARGET_A, 'unsubscribed');
    expect(snapshots).toHaveLength(count);
  });
});

describe('sealed admission, refusal, save and retry close', () => {
  it('multi-target pre-freeze debounce text refuses ack, exact resume then saves and closes cleanly', async () => {
    await bootAndEnsure(); await bootAndEnsure(TARGET_B); await bootAndEnsure(TARGET_OTHER_RECORDING);
    for (const target of [TARGET_A, TARGET_B, TARGET_OTHER_RECORDING]) editLedger.acceptInput(target, target.field);
    editLedger.freeze('first');
    await expect(editLedger.acknowledgeFrozen('first')).rejects.toThrow(/resume.*save/);
    expect(invokeMock.mock.calls.filter((c) => c[0] === 'acknowledge_edit_frontier')).toHaveLength(0);
    expect(editLedger.resume('wrong')).toBe(false);
    expect(editLedger.resume('first')).toBe(true);
    for (const target of [TARGET_A, TARGET_B, TARGET_OTHER_RECORDING]) await editLedger.commit(target, target.field);
    editLedger.freeze('retry');
    await expect(editLedger.acknowledgeFrozen('retry')).resolves.toBeUndefined();
    for (const target of [TARGET_A, TARGET_B, TARGET_OTHER_RECORDING]) {
      expect(editLedger.acceptInput(target, 'late')).toMatchObject({ accepted: false });
      expect(editLedger.getLatest(target)).toBe(target.field);
    }
    expect(editLedger.frozenReport('retry').hasUnsettledWork).toBe(false);
  });
  it('held pre-freeze registration refuses ack until its real continuation finishes', async () => {
    await bootAndEnsure();
    const sim = invokeMock.getMockImplementation()!;
    let release!: () => void;
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === 'register_edit_operation') await new Promise<void>((resolve) => { release = resolve; });
      return sim(cmd, args);
    });
    const commit = editLedger.commit(TARGET_A, 'retained inflight');
    editLedger.freeze('held');
    await expect(editLedger.acknowledgeFrozen('held')).rejects.toThrow(/retained/);
    release(); await commit;
    await expect(editLedger.acknowledgeFrozen('held')).resolves.toBeUndefined();
    expect(editLedger.getLatest(TARGET_A)).toBe('retained inflight');
  });
  it('failed ack stays sealed; conflict/retry with new durable envelope does not permanently block close', async () => {
    await bootAndEnsure();
    SIM.externalBump.set(`${TARGET_A.recordingId}|${TARGET_A.field}`, 1n);
    await editLedger.commit(TARGET_A, 'retained');
    editLedger.freeze('conflict');
    await expect(editLedger.acknowledgeFrozen('conflict')).rejects.toThrow(/retained/);
    editLedger.resume('conflict');
    editLedger.refreshGeneration(TARGET_A, '1');
    await editLedger.retryNew(TARGET_A);
    editLedger.freeze('retry');
    const sim = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation(async (cmd, args) => { if (cmd === 'acknowledge_edit_frontier') throw new Error('transport lost'); return sim(cmd, args); });
    await expect(editLedger.acknowledgeFrozen('retry')).rejects.toThrow('transport lost');
    expect(editLedger.isFrozen()).toBe(true);
    expect(editLedger.frozenReport('retry').hasUnsettledWork).toBe(false);
    expect(editLedger.getLatest(TARGET_A)).toBe('retained');
  });
});

describe('freeze/resume participant interface (S16-7/8 frontend half)', () => {
  it('freeze stores the closing attempt; only the exact attempt may resume', async () => {
    await bootAndEnsure();
    editLedger.acceptInput(TARGET_A, 'before freeze');
    editLedger.freeze('attempt-uuid-A');
    expect(editLedger.isFrozen()).toBe(true);
    expect(editLedger.frozenAttemptId()).toBe('attempt-uuid-A');
    expect(editLedger.resume('attempt-uuid-B')).toBe(false);
    expect(editLedger.isFrozen()).toBe(true);
    expect(editLedger.resume('attempt-uuid-A')).toBe(true);
    expect(editLedger.isFrozen()).toBe(false);
  });

  it('seal refuses NEW input but preserves all previously admitted debounce text', async () => {
    await bootAndEnsure();
    editLedger.acceptInput(TARGET_A, 'accepted before freeze');
    editLedger.freeze('attempt-uuid-A');
    expect(editLedger.frozenReport('attempt-uuid-A').hasUnsettledWork).toBe(true);
    expect(editLedger.acceptInput(TARGET_A, 'not accepted')).toEqual({ accepted: false, attempt: 'attempt-uuid-A', reason: 'closing-read-only' });
    expect(editLedger.getLatest(TARGET_A)).toBe('accepted before freeze');
    editLedger.resume('attempt-uuid-A');
    expect(editLedger.getLatest(TARGET_A)).toBe('accepted before freeze');
    expect(editLedger.isSaved(TARGET_A)).toBe(false);
  });

  it('retained frontier RED invariant: a clean acknowledged freeze cannot admit invisible work', async () => {
    await bootAndEnsure();
    editLedger.freeze('attempt-uuid-A');
    expect(editLedger.frozenReport('attempt-uuid-A').hasUnsettledWork).toBe(false);
    await editLedger.acknowledgeFrozen('attempt-uuid-A');
    editLedger.acceptInput(TARGET_A, 'synthetic post-ack draft');
    expect(editLedger.frozenReport('attempt-uuid-A').hasUnsettledWork).toBe(false);
    expect(editLedger.getLatest(TARGET_A)).toBe(null);
    expect(editLedger.resume('stale')).toBe(false);
    expect(editLedger.isFrozen()).toBe(true);
    expect(editLedger.resume('attempt-uuid-A')).toBe(true);
  });

  it('commit dispatch is refused while frozen', async () => {
    await bootAndEnsure();
    editLedger.freeze('attempt-uuid-A');
    await expect(editLedger.commit(TARGET_A, 'x')).rejects.toThrow(/frozen/i);
  });
});

describe('purge eviction — close-barrier unblock & RAM PHI clearance', () => {
  afterEach(() => {
    vi.useRealTimers();
    editorFrontier.resetForTests();
  });

  it('evictRecordings removes purged PHI entries + publication seals and unblocks close barrier while keeping other recordings', async () => {
    await bootAndEnsure();
    editLedger.ensureTarget({
      ...TARGET_B,
      sessionId: IDS.sessionId,
      baseGeneration: '0',
    });
    editLedger.ensureTarget({
      ...TARGET_OTHER_RECORDING,
      sessionId: IDS.sessionId,
      baseGeneration: '0',
    });

    // Leave unsettled dirty PHI on TARGET_A & TARGET_B (same recording) and saved text on TARGET_OTHER_RECORDING.
    editLedger.acceptInput(TARGET_A, 'Patient John Doe private transcript');
    editLedger.acceptInput(TARGET_B, 'Private SOAP note');
    await editLedger.commit(TARGET_OTHER_RECORDING, 'other recording content');
    editLedger.sealPublication('pub-nonce-1', [TARGET_A, TARGET_OTHER_RECORDING]);

    // Before eviction: close barrier refuses because TARGET_A/B are unsettled.
    editLedger.freeze('attempt-before-evict');
    expect(editLedger.frozenReport('attempt-before-evict').hasUnsettledWork).toBe(true);
    await expect(editLedger.acknowledgeFrozen('attempt-before-evict')).rejects.toThrow(/retained/);
    editLedger.resume('attempt-before-evict');

    // Evict the purged recording.
    editLedger.evictRecordings([TARGET_A.recordingId]);

    expect(editLedger.getLatest(TARGET_A)).toBeNull();
    expect(editLedger.getLatest(TARGET_B)).toBeNull();
    expect(editLedger.needsAttention(TARGET_A)).toBe(false);
    expect(editLedger.needsAttention(TARGET_B)).toBe(false);
    expect(editLedger.publicationSealed(TARGET_A)).toBe(false);
    // Unrelated recording's text and publication seal remain intact.
    expect(editLedger.getLatest(TARGET_OTHER_RECORDING)).toBe('other recording content');
    expect(editLedger.publicationSealed(TARGET_OTHER_RECORDING)).toBe(true);

    // After eviction: close barrier reports clean and acknowledges!
    editLedger.freeze('attempt-after-evict');
    expect(editLedger.frozenReport('attempt-after-evict').hasUnsettledWork).toBe(false);
    await expect(editLedger.acknowledgeFrozen('attempt-after-evict')).resolves.toBeUndefined();
    editLedger.resume('attempt-after-evict');
  });

  it('editorFrontier.evictRecordings cancels pending autosave timers and clears identities/tokens', async () => {
    vi.useFakeTimers();
    await bootAndEnsure();

    const identityA = {
      appEpoch: IDS.appEpoch,
      sessionId: IDS.sessionId,
      recordingId: TARGET_A.recordingId,
      incarnation: TARGET_A.incarnation,
      generations: {
        transcript: '0',
        soap_note: '0',
        referral: '0',
        letter: '0',
        peer_discussion: '0',
        chat: '0',
        synopsis: '0',
      },
    };
    const identityOther = {
      ...identityA,
      recordingId: TARGET_OTHER_RECORDING.recordingId,
      incarnation: TARGET_OTHER_RECORDING.incarnation,
    };

    editorFrontier.adoptIdentity(identityA);
    editorFrontier.adoptIdentity(identityOther);
    editLedger.acceptInput(TARGET_A, 'pending autosave draft');
    editorFrontier.schedule(TARGET_A, 'pending autosave draft');

    const callsBefore = invokeMock.mock.calls.length;
    editorFrontier.evictRecordings([TARGET_A.recordingId]);
    editLedger.evictRecordings([TARGET_A.recordingId]);

    expect(editorFrontier.identity(TARGET_A.recordingId)).toBeUndefined();
    expect(editorFrontier.token(TARGET_A)).toBe(0);
    expect(editorFrontier.hasDraft(TARGET_A.recordingId)).toBe(false);
    // Unrelated recording remains tracked.
    expect(editorFrontier.identity(TARGET_OTHER_RECORDING.recordingId)).toEqual(identityOther);

    // Advancing past the 1000ms debounce must NOT fire register/save IPC for the evicted recording.
    await vi.advanceTimersByTimeAsync(2000);
    expect(invokeMock.mock.calls.length).toBe(callsBefore);
  });

  it('#11-10: commit() rejects when publicationSealed(target) is true', async () => {
    await bootAndEnsure();
    editLedger.acceptInput(TARGET_A, 'before seal');
    editLedger.sealPublication('pub-nonce-1', [TARGET_A]);
    await expect(editLedger.commit(TARGET_A, 'during seal')).rejects.toThrow(/sealed/i);
    expect(registeredPayloads()).toHaveLength(0);
    editLedger.releasePublication('pub-nonce-1');
    await editLedger.commit(TARGET_A, 'after release');
    expect(editLedger.isSaved(TARGET_A)).toBe(true);
  });

  it('#11-3: editorFrontier.retry() cancels pending debounce timer and serializes onto saves (no self-conflict or duplicate commit)', async () => {
    vi.useFakeTimers();
    await bootAndEnsure();
    const identityA = {
      appEpoch: IDS.appEpoch,
      sessionId: IDS.sessionId,
      recordingId: TARGET_A.recordingId,
      incarnation: TARGET_A.incarnation,
      generations: {
        transcript: '0',
        soap_note: '0',
        referral: '0',
        letter: '0',
        peer_discussion: '0',
        chat: '0',
        synopsis: '0',
      },
    };
    editorFrontier.adoptIdentity(identityA);
    editLedger.acceptInput(TARGET_A, 'debounced text');
    editorFrontier.schedule(TARGET_A, 'debounced text');
    expect(editorFrontier.hasPendingTimer(TARGET_A)).toBe(true);

    // Retry while debounce timer is pending cancels timer and dispatches once.
    await editorFrontier.retry(TARGET_A);
    expect(editorFrontier.hasPendingTimer(TARGET_A)).toBe(false);
    expect(editLedger.isSaved(TARGET_A)).toBe(true);

    // Advancing past the original 1s debounce must NOT trigger a second commit.
    await vi.advanceTimersByTimeAsync(1500);
    expect(registeredPayloads()).toHaveLength(1);
    expect(editLedger.opStates(TARGET_A)).toEqual(['acknowledged']);
  });

  it('IPC-3: retrySave refuses non-retryable failures and editorFrontier.retry mints a fresh operation instead of looping', async () => {
    await bootAndEnsure();
    const identityA = {
      appEpoch: IDS.appEpoch,
      sessionId: IDS.sessionId,
      recordingId: TARGET_A.recordingId,
      incarnation: TARGET_A.incarnation,
      generations: {
        transcript: '0',
        soap_note: '0',
        referral: '0',
        letter: '0',
        peer_discussion: '0',
        chat: '0',
        synopsis: '0',
      },
    };
    editorFrontier.adoptIdentity(identityA);

    const baseImpl = invokeMock.getMockImplementation()!;
    let failNonRetryableOnce = true;
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === 'save_edit_operation' && failNonRetryableOnce) {
        failNonRetryableOnce = false;
        return { status: 'failed', reason: 'permanent validation error', retryable: false };
      }
      return baseImpl(cmd, args);
    });

    await editLedger.commit(TARGET_A, 'non-retryable edit');
    const failedOpId = editLedger.currentOperationId(TARGET_A)!;
    expect(editLedger.opState(TARGET_A, failedOpId)).toBe('failed');
    expect(editLedger.isOpRetryable(TARGET_A, failedOpId)).toBe(false);

    // Direct retrySave must refuse to re-save the non-retryable opId.
    await expect(editLedger.retrySave(TARGET_A, failedOpId)).rejects.toThrow(/not retryable/i);

    // editorFrontier.retry recovers by minting a NEW operation UUID rather than looping retrySave.
    await editorFrontier.retry(TARGET_A);
    const recoveredOpId = editLedger.currentOperationId(TARGET_A)!;
    expect(recoveredOpId).not.toBe(failedOpId);
    expect(editLedger.isSaved(TARGET_A)).toBe(true);
  });

  it('#11-17: prunes superseded acknowledged plaintext PHI while keeping metadata and current acknowledged value', async () => {
    await bootAndEnsure();
    await editLedger.commit(TARGET_A, 'Sensitive Patient History v1');
    const op1 = editLedger.currentOperationId(TARGET_A)!;
    expect(editLedger.envelopeOf(TARGET_A, op1)?.value).toBe('Sensitive Patient History v1');

    await editLedger.commit(TARGET_A, 'Sensitive Patient History v2');
    const op2 = editLedger.currentOperationId(TARGET_A)!;

    // Op 1 was superseded by acknowledged Op 2 -> plaintext value pruned to '', metadata preserved & frozen.
    expect(editLedger.envelopeOf(TARGET_A, op1)?.value).toBe('');
    expect(editLedger.envelopeOf(TARGET_A, op1)?.operationId).toBe(op1);
    expect(editLedger.envelopeOf(TARGET_A, op1)?.expectedGeneration).toBe('0');
    expect(Object.isFrozen(editLedger.envelopeOf(TARGET_A, op1))).toBe(true);
    // Current acknowledged Op 2 retains its value so isSaved/savedReceipt stay truthful.
    expect(editLedger.envelopeOf(TARGET_A, op2)?.value).toBe('Sensitive Patient History v2');
    expect(editLedger.isSaved(TARGET_A)).toBe(true);
  });
});
