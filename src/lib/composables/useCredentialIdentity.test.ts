import { describe, expect, it, vi } from 'vitest';
import { useCredentialIdentity } from './useCredentialIdentity.svelte';

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (err: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe('useCredentialIdentity', () => {
  it('pre-fills draftKey from keychain baseline and never bumps identity on no-op bearer re-save', async () => {
    const readKey = vi.fn(async () => 'pairing-bearer');
    const cred = useCredentialIdentity('ollama_api_key', { readKey });

    await cred.loadBaseline();
    expect(cred.draftKey).toBe('pairing-bearer');
    expect(cred.identity).toBe(0);

    // Re-saving the exact same bearer must not advance identity.
    expect(cred.recordSave('pairing-bearer', 1)).toBe(false);
    expect(cred.identity).toBe(0);
  });

  it('bumps identity on real key change and on clearing a stored key to empty string', async () => {
    const readKey = vi.fn(async () => 'pairing-bearer');
    const cred = useCredentialIdentity('omlx_api_key', { readKey });
    await cred.loadBaseline();

    expect(cred.recordSave('custom-key', 1)).toBe(true);
    expect(cred.identity).toBe(1);

    // Re-saving the same custom key is a no-op.
    expect(cred.recordSave('custom-key', 2)).toBe(false);
    expect(cred.identity).toBe(1);

    // Clearing to "" is a real change from 'custom-key'.
    expect(cred.recordSave('', 3)).toBe(true);
    expect(cred.identity).toBe(2);
  });

  it('treats empty string as distinct from absent null (matching backend storage)', async () => {
    const readKey = vi.fn(async () => null);
    const cred = useCredentialIdentity('lmstudio_api_key', { readKey });
    await cred.loadBaseline();
    expect(cred.draftKey).toBe('');

    // Storing "" when key was previously absent (null) IS a change (backend stores "").
    expect(cred.recordSave('', 1)).toBe(true);
    expect(cred.identity).toBe(1);

    // Storing "" again is now a no-op.
    expect(cred.recordSave('', 2)).toBe(false);
    expect(cred.identity).toBe(1);
  });

  it('does not bump identity on save before getApiKey resolves if late getApiKey confirms no-op re-save', async () => {
    const pending = deferred<string | null>();
    const cred = useCredentialIdentity('ollama_api_key', { readKey: () => pending.promise });

    const baselinePromise = cred.loadBaseline();
    cred.draftKey = 'pairing-bearer';
    // Save lands before initial getApiKey resolves: baseline is unknown, so don't bump yet.
    expect(cred.recordSave('pairing-bearer', 1)).toBe(false);
    expect(cred.identity).toBe(0);

    // Late baseline resolves with the same value: still no bump.
    pending.resolve('pairing-bearer');
    await baselinePromise;
    expect(cred.identity).toBe(0);
    expect(cred.draftKey).toBe('pairing-bearer');
  });

  it('R8-W1: bumps identity when late getApiKey resolves with a different baseline before authoritative fetch', async () => {
    const pending = deferred<string | null>();
    const cred = useCredentialIdentity('ollama_api_key', { readKey: () => pending.promise });

    const baselinePromise = cred.loadBaseline();
    cred.draftKey = 'custom-key';
    expect(cred.recordSave('custom-key', 1)).toBe(false);
    expect(cred.identity).toBe(0);

    // Late baseline reveals the prior stored key was different — reconcile!
    pending.resolve('pairing-bearer');
    await baselinePromise;
    expect(cred.identity).toBe(1);
    // Must never clobber the user's editor value.
    expect(cred.draftKey).toBe('custom-key');
  });

  it('R8-W1: does NOT bump identity on late getApiKey after a post-save authoritative fetch already answered', async () => {
    const pending = deferred<string | null>();
    const cred = useCredentialIdentity('ollama_api_key', { readKey: () => pending.promise });

    const baselinePromise = cred.loadBaseline();
    cred.draftKey = 'custom-key';
    expect(cred.recordSave('custom-key', 2)).toBe(false);

    // A fetch with token <= tokenAtSave is NOT authoritative for this save.
    cred.acknowledgeAuthoritativeFetch(2);
    // A fetch with token > tokenAtSave IS authoritative and clears unverifiedSave.
    cred.acknowledgeAuthoritativeFetch(3);

    pending.resolve('pairing-bearer');
    await baselinePromise;
    expect(cred.identity).toBe(0);
  });

  it('does not bump identity when getApiKey rejects and user saves while baseline is unknown', async () => {
    const readKey = vi.fn(async () => {
      throw new Error('keychain locked');
    });
    const cred = useCredentialIdentity('omlx_api_key', { readKey });

    await cred.loadBaseline();
    expect(cred.recordSave('pairing-bearer', 1)).toBe(false);
    expect(cred.identity).toBe(0);

    // A subsequent change from the saved value DOES bump identity.
    expect(cred.recordSave('other-key', 2)).toBe(true);
    expect(cred.identity).toBe(1);
  });

  it('ignores late baseline resolution after dispose()', async () => {
    const pending = deferred<string | null>();
    const cred = useCredentialIdentity('ollama_api_key', { readKey: () => pending.promise });

    const baselinePromise = cred.loadBaseline();
    cred.recordSave('custom-key', 1);
    cred.dispose();

    pending.resolve('pairing-bearer');
    await baselinePromise;
    expect(cred.identity).toBe(0);
  });

  it('syncBaseline refreshes persistedKey after backend out-of-band bearer adoption without bumping identity', async () => {
    let stored: string | null = null;
    const cred = useCredentialIdentity('omlx_api_key', { readKey: async () => stored });
    await cred.loadBaseline();
    expect(cred.draftKey).toBe('');

    // Backend writes pairing bearer during use_paired_ai_provider.
    stored = 'new-pairing-bearer';
    await cred.syncBaseline();
    expect(cred.draftKey).toBe('new-pairing-bearer');
    expect(cred.identity).toBe(0);

    // Re-saving that adopted bearer is now a no-op.
    expect(cred.recordSave('new-pairing-bearer', 4)).toBe(false);
    expect(cred.identity).toBe(0);
  });
});
