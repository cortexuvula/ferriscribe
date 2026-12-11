import { describe, expect, it, vi } from 'vitest';
import { useTestConnection } from './useTestConnection.svelte';

describe('useTestConnection', () => {
  it('walks idle → testing → success with the test message', async () => {
    const t = useTestConnection();
    expect(t.status).toBe('idle');

    const pending = t.run(async () => '3 models visible');
    expect(t.status).toBe('testing');
    await pending;
    expect(t.status).toBe('success');
    expect(t.message).toBe('3 models visible');
  });

  it('maps a rejected test to error with a formatted message', async () => {
    const t = useTestConnection();
    await t.run(async () => {
      throw new Error('Ollama at http://x is offline');
    });
    expect(t.status).toBe('error');
    expect(t.message).toContain('offline');
  });

  it('ignores re-entrant runs while a test is in flight', async () => {
    const t = useTestConnection();
    const inner = vi.fn(async () => 'first');
    const second = vi.fn(async () => 'second');
    const first = t.run(inner);
    await t.run(second); // ignored — status is 'testing'
    await first;
    expect(inner).toHaveBeenCalledTimes(1);
    expect(second).not.toHaveBeenCalled();
    expect(t.message).toBe('first');
  });

  it('reset clears status and message', async () => {
    const t = useTestConnection();
    await t.run(async () => 'ok');
    t.reset();
    expect(t.status).toBe('idle');
    expect(t.message).toBe('');
  });

  it('a run superseded while in flight cannot publish over the newer result', async () => {
    const t = useTestConnection();
    let finishOld!: (message: string) => void;
    const old = t.run(() => new Promise<string>((resolve) => { finishOld = resolve; }));
    expect(t.status).toBe('testing');

    // The config changed under the old test: its answer no longer describes
    // anything, and a newer test is run against the new one.
    t.reset();
    await t.run(async () => 'newer result');

    finishOld('older result');
    await old;

    expect(t.status).toBe('success');
    expect(t.message).toBe('newer result');
  });

  it('a superseded FAILURE cannot overwrite a newer success either', async () => {
    const t = useTestConnection();
    let failOld!: (reason: Error) => void;
    const old = t.run(() => new Promise<string>((_resolve, reject) => { failOld = reject; }));
    t.reset();
    await t.run(async () => 'newer result');

    failOld(new Error('older failure'));
    await old;

    expect(t.status).toBe('success');
    expect(t.message).toBe('newer result');
  });

  it('reports whether its own result is the one on show', async () => {
    const t = useTestConnection();
    expect(await t.run(async () => 'mine')).toBe(true);

    // Reset, then nothing newer: the old run settles into an idle status.
    let finish!: (message: string) => void;
    const superseded = t.run(() => new Promise<string>((resolve) => { finish = resolve; }));
    t.reset();
    finish('late');
    expect(await superseded).toBe(false);
    expect(t.status).toBe('idle');
    expect(t.message).toBe('');
  });

  it('a discarded run returning null clears its own testing state without disturbing a newer run', async () => {
    const t = useTestConnection();
    // Still the owner when discarded: returns to idle and reports false.
    expect(await t.run(async () => null)).toBe(false);
    expect(t.status).toBe('idle');
    expect(t.message).toBe('');

    // Superseded before returning null: leaves the newer run's testing/result intact.
    let finishOld!: (value: string | null) => void;
    const old = t.run(() => new Promise<string | null>((resolve) => { finishOld = resolve; }));
    t.reset();
    let finishNew!: (value: string | null) => void;
    const newer = t.run(() => new Promise<string | null>((resolve) => { finishNew = resolve; }));
    expect(t.status).toBe('testing');

    finishOld(null);
    expect(await old).toBe(false);
    expect(t.status).toBe('testing');

    finishNew('newer connected');
    expect(await newer).toBe(true);
    expect(t.status).toBe('success');
    expect(t.message).toBe('newer connected');
  });
});
