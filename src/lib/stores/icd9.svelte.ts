/**
 * Frontend cache for ICD code validation:
 * - BC MSP ICD-9 code set (`get_icd9_code_set`) + descriptions
 *   (`get_icd9_descriptions`) for fast local ICD-9 validation.
 * - Reactive per-code validation cache (`validationCache`) backed by bounded
 *   Rust `validate_icd_codes` IPC calls (<= 64 items per batch) for ICD-10-CM,
 *   WHO ICD-11 MMS, and ICD-9 fallback — avoiding shipping 74k+ ICD-10-CM or
 *   35k+ ICD-11 MMS entries over IPC to JavaScript.
 *
 * Consumers call `resolveIcdCodes` synchronously (reading `codeSet`,
 * `descriptions`, and `validationCache`) and trigger `ensureValidated(items)`
 * inside a `$effect`. Failures leave entries uncached (`valid: null`, neutral
 * chip) and set `validationError = true` (or `loadError = true` for ICD-9)
 * so the UI can offer a Retry action without false amber warnings.
 */
import { invoke } from '@tauri-apps/api/core';
import {
  icdValidationCacheKey,
  type IcdValidationRequestItem,
  type IcdValidationResult,
} from '../icd';

/** Matches `MAX_VALIDATE_ICD_CODES` in `src-tauri/src/commands/icd.rs`. */
const MAX_VALIDATE_BATCH_SIZE = 64;

class Icd9Store {
  /** The full set of MSP-accepted codes, or null while loading. */
  codeSet = $state<Set<string> | null>(null);
  /** True once the ICD-9 set load has resolved (success or failure). */
  loaded = $state(false);
  /** True if the ICD-9 set load failed; chips render neutrally when set. */
  loadError = $state(false);
  /** Official ICD-9 code → description map for list titles, or null while
   *  loading / after a failure (cosmetic fallback only). */
  descriptions = $state<Map<string, string> | null>(null);
  /** Reactive cache of Rust `validate_icd_codes` results keyed by
   *  `icdValidationCacheKey(kind, code)`. Replaced with a fresh Map on update
   *  so Svelte 5 `$derived` consumers re-evaluate cleanly. */
  validationCache = $state<Map<string, IcdValidationResult>>(new Map());
  /** True if the latest `validate_icd_codes` call for the active context failed. */
  validationError = $state(false);

  private loadPromise: Promise<void> | null = null;
  private descPromise: Promise<void> | null = null;
  /** Maps cache key -> token of the in-flight batch currently validating it. */
  private inFlightTokens = new Map<string, number>();
  private batchSeq = 0;
  private contextGen = 0;
  private activeContextKey: string | null = null;
  private lastItems: IcdValidationRequestItem[] = [];

  /** True when either the ICD-9 set load or batch code validation failed. */
  get hasValidationError(): boolean {
    return this.loadError || this.validationError;
  }

  /**
   * Triggers a load if one hasn't started (or the last one failed).
   * Safe to call from multiple components — returns a shared promise so
   * the command fires once per pending attempt. After a failure, the
   * guard is cleared so a caller can retry.
   */
  load(): Promise<void> {
    if (this.loadPromise) return this.loadPromise;
    this.loadPromise = this.doLoad();
    return this.loadPromise;
  }

  /** Retries the ICD-9 set load after a failure (clears the guard first). */
  retry(): Promise<void> {
    this.loadPromise = null;
    return this.load();
  }

  /** Retries the description load after a failure (clears the guard). */
  retryDescriptions(): Promise<void> {
    this.descPromise = null;
    return this.loadDescriptions();
  }

  /**
   * Ensure all requested `(kind, code)` items are validated against the Rust
   * backend catalogs.
   *
   * - Deduplicates already-cached and in-flight `(kind, normalizedCode)` keys.
   * - Skips `icd9` items when the local MSP `codeSet` is already loaded.
   * - Chunks batches into <= 64 items per `validate_icd_codes` IPC call.
   * - Guards against recording-switch races via `contextKey`: when the active
   *   context changes, stale in-flight completions discard their state/error
   *   mutations while still cleaning up their in-flight markers.
   */
  async ensureValidated(
    items: IcdValidationRequestItem[],
    contextKey?: string,
  ): Promise<void> {
    if (contextKey !== undefined && contextKey !== this.activeContextKey) {
      this.activeContextKey = contextKey;
      this.contextGen += 1;
      // Previous-context results will be discarded below, so they cannot
      // satisfy a new context's requests for the same keys. Let the new
      // context fetch them; token checks keep stale cleanup from removing
      // the replacement requests' markers.
      this.inFlightTokens.clear();
      this.validationError = false;
    }
    const reqGen = this.contextGen;
    this.lastItems = items.slice();

    const toFetch: { key: string; item: IcdValidationRequestItem }[] = [];
    const seen: Record<string, true> = {};
    for (const item of items) {
      const trimmed = item.code.trim();
      if (!trimmed) continue;
      // ICD-9 already validates synchronously against `codeSet` once loaded.
      if (item.kind === 'icd9' && this.codeSet !== null) continue;
      const key = icdValidationCacheKey(item.kind, trimmed);
      if (seen[key]) continue;
      if (this.validationCache.has(key)) continue;
      if (this.inFlightTokens.has(key)) continue;
      seen[key] = true;
      toFetch.push({ key, item: { code: trimmed, kind: item.kind } });
    }

    if (toFetch.length === 0) return;

    const token = ++this.batchSeq;
    for (const { key } of toFetch) {
      this.inFlightTokens.set(key, token);
    }

    let anyFailed = false;
    const collected: [string, IcdValidationResult][] = [];

    try {
      for (let i = 0; i < toFetch.length; i += MAX_VALIDATE_BATCH_SIZE) {
        const slice = toFetch.slice(i, i + MAX_VALIDATE_BATCH_SIZE);
        const results = await invoke<IcdValidationResult[]>('validate_icd_codes', {
          codes: slice.map((s) => s.item),
        });
        for (let j = 0; j < slice.length; j++) {
          const res = results[j];
          if (!res) continue;
          collected.push([slice[j].key, res]);
          const normKey = icdValidationCacheKey(res.kind, res.normalized_code);
          collected.push([normKey, res]);
        }
      }
    } catch (err) {
      anyFailed = true;
      console.error(`Failed to validate ICD codes (batch size=${toFetch.length}):`, err);
    } finally {
      for (const { key } of toFetch) {
        if (this.inFlightTokens.get(key) === token) {
          this.inFlightTokens.delete(key);
        }
      }
    }

    // Recording-switch race guard: discard stale completions from a previous
    // context so they cannot publish stale errors or results onto the new view.
    if (reqGen !== this.contextGen) return;

    if (collected.length > 0) {
      this.validationCache = new Map([...this.validationCache, ...collected]);
    }

    if (anyFailed) {
      this.validationError = true;
    } else {
      this.validationError = false;
    }
  }

  /** Retry any failed ICD-9 set load and/or failed batch validation items. */
  async retryValidation(): Promise<void> {
    const tasks: Promise<void>[] = [];
    if (this.loadError) {
      tasks.push(this.retry());
    }
    if (this.validationError || this.lastItems.length > 0) {
      this.validationError = false;
      tasks.push(this.ensureValidated(this.lastItems));
    }
    await Promise.all(tasks);
  }

  /** Clear cached batch validations and in-flight bookkeeping (used in tests). */
  clearValidationCache(): void {
    this.validationCache = new Map();
    this.validationError = false;
    this.inFlightTokens.clear();
    this.lastItems = [];
    this.activeContextKey = null;
    this.contextGen += 1;
  }

  /**
   * Loads the official MSP code → description map (best-effort, deduped
   * like `load`). Failures leave `descriptions` null — the billing-code
   * list then shows only descriptions found in the note text. The guard
   * is cleared on failure so a later call can retry.
   */
  loadDescriptions(): Promise<void> {
    if (this.descPromise) return this.descPromise;
    this.descPromise = this.doLoadDescriptions();
    return this.descPromise;
  }

  private async doLoadDescriptions(): Promise<void> {
    try {
      const obj = await invoke<Record<string, string>>('get_icd9_descriptions');
      this.descriptions = new Map(Object.entries(obj));
    } catch (err) {
      console.error('Failed to load ICD-9 descriptions:', err);
      // Cosmetic only — code validation (codeSet) is unaffected. Leave
      // descriptions null and clear the guard so a caller can retry.
      this.descPromise = null;
    }
  }

  private async doLoad(): Promise<void> {
    try {
      const codes = await invoke<string[]>('get_icd9_code_set');
      this.codeSet = new Set(codes);
      this.loaded = true;
      this.loadError = false;
    } catch (err) {
      console.error('Failed to load ICD-9 code set:', err);
      // Leave codeSet null — validation treats null as "can't validate",
      // so chips render neutrally rather than as false warnings. Clear the
      // guard so a caller (or the retry notice) can re-attempt.
      this.loaded = true;
      this.loadError = true;
      this.loadPromise = null;
    }
  }
}

export const icd9 = new Icd9Store();
