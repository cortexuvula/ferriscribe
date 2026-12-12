import { getApiKey } from '../api/settings';

export interface CredentialIdentityOptions {
  /** Override the keychain read function (primarily for unit tests). */
  readKey?: (slot: string) => Promise<string | null>;
}

/**
 * Credential-identity state machine for a single keychain API-key slot
 * (extracted verbatim from `SttRemoteSection.svelte`'s `fe686839` design so
 * `ollama_api_key`, `lmstudio_api_key`, and `omlx_api_key` share one
 * race-tested implementation).
 *
 * Key invariants:
 * - `identity` is an opaque monotonic counter — it never contains plaintext.
 * - `identity` advances ONLY when `setApiKey` succeeds with a genuinely
 *   different value than what was already persisted (`null` absent vs `string`,
 *   exact equality, so `""` is distinct from `null`).
 * - Re-saving the loaded pairing bearer (before or after `getApiKey` resolves,
 *   or when `getApiKey` rejects) or a failed `setApiKey` never bumps `identity`.
 * - If a save lands while the baseline `getApiKey` is still in flight
 *   (`persistedKey === undefined`), `unverifiedSave` records `{ key, tokenAtSave }`.
 *   If `getApiKey` resolves later BEFORE an authoritative post-save capability
 *   fetch settles, `R8-W1` reconciles whether the key actually changed. Once a
 *   post-save fetch with `fetchToken > tokenAtSave` publishes,
 *   `acknowledgeAuthoritativeFetch` clears `unverifiedSave` so a late baseline
 *   read can never spuriously bump `identity`.
 */
export function useCredentialIdentity(slot: string, options: CredentialIdentityOptions = {}) {
  const readKey = options.readKey ?? getApiKey;

  let draftKey = $state('');
  let keyIdentity = $state(0);

  /** Last known persisted value of `slot`: `undefined` before initial load
   *  resolves, `null` when absent, or the exact stored string (`""` is distinct
   *  from `null`, matching backend key storage). Never logged or displayed. */
  let persistedKey: string | null | undefined = undefined;

  /** Tracks a successful `setApiKey` that landed while `persistedKey` was
   *  still `undefined` (unknown baseline). Reconciled if the initial
   *  `getApiKey` resolves later before a post-save capability response
   *  authoritatively observes the new state. Never logged or displayed. */
  let unverifiedSave: { key: string; tokenAtSave: number } | null = null;

  let baselineGen = 0;
  let disposed = false;

  /** Read the current keychain baseline into `persistedKey` and pre-fill
   *  `draftKey` if empty. Safe to call on mount; never overwrites a save that
   *  landed while the read was in flight. */
  function loadBaseline(): Promise<void> {
    const gen = ++baselineGen;
    return readKey(slot)
      .then((key) => {
        if (disposed || gen !== baselineGen) return;
        if (persistedKey === undefined) {
          persistedKey = key;
          if (key && !draftKey) draftKey = key;
          return;
        }
        // R8-W1: A save landed before this initial read resolved. Never
        // overwrite the saved value or editor; reconcile whether that save
        // actually changed the stored credential if no post-save capability
        // response has already authoritatively answered.
        if (unverifiedSave !== null) {
          const changed = unverifiedSave.key !== key;
          unverifiedSave = null;
          if (changed) keyIdentity += 1;
        }
      })
      .catch(() => {
        // Keychain unavailable/miss — leave baseline unknown.
      });
  }

  /** Re-sync the baseline after an out-of-band backend mutation (such as
   *  `use_paired_ai_provider` copying the pairing bearer into this slot)
   *  without advancing `identity`. */
  function syncBaseline(): Promise<void> {
    persistedKey = undefined;
    unverifiedSave = null;
    draftKey = '';
    return loadBaseline();
  }

  /** Record a SUCCESSFUL `setApiKey(slot, savedKey)` write. Callers MUST NOT
   *  invoke this if `setApiKey` rejected. Returns `true` if `identity` advanced
   *  synchronously. */
  function recordSave(savedKey: string, tokenAtSave: number): boolean {
    if (persistedKey === undefined) {
      // Baseline unknown (initial read still pending or failed): do NOT treat
      // unknown as proof of inequality. Record the save for reconciliation when
      // the baseline or post-save discovery resolves.
      persistedKey = savedKey;
      unverifiedSave = { key: savedKey, tokenAtSave };
      return false;
    }
    if (savedKey !== persistedKey) {
      persistedKey = savedKey;
      unverifiedSave = null;
      keyIdentity += 1;
      return true;
    }
    return false;
  }

  /** Clear any pending `unverifiedSave` once a capability fetch started AFTER
   *  that save (`fetchToken > tokenAtSave`) has authoritatively answered. */
  function acknowledgeAuthoritativeFetch(fetchToken: number): void {
    if (unverifiedSave !== null && fetchToken > unverifiedSave.tokenAtSave) {
      unverifiedSave = null;
    }
  }

  function dispose(): void {
    disposed = true;
  }

  return {
    slot,
    get draftKey() {
      return draftKey;
    },
    set draftKey(value: string) {
      draftKey = value;
    },
    get identity() {
      return keyIdentity;
    },
    loadBaseline,
    syncBaseline,
    recordSave,
    acknowledgeAuthoritativeFetch,
    dispose,
  };
}

export type CredentialIdentityHandle = ReturnType<typeof useCredentialIdentity>;
