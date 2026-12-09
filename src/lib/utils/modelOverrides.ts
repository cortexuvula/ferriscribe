/**
 * Per-feature model overrides (`ocr_model`, `translation_model`) and the
 * staleness rule they share: an id stored from one provider's list that the
 * newly-active provider doesn't offer would silently 404 at request time,
 * so a provider switch must clear it.
 */
import type { AppConfig } from '../types';

/** AppConfig fields holding optional per-feature model overrides. */
export const FEATURE_MODEL_FIELDS = ['ocr_model', 'translation_model'] as const;

export type FeatureModelField = (typeof FEATURE_MODEL_FIELDS)[number];

/**
 * Id tokens that mark a model as built for a specialized task — OCR,
 * embeddings, reranking, speech, safety classification — rather than chat
 * generation. The trailing group names embedding-only families whose ids
 * carry no task word (`minilm`, `embeddinggemma`, `bge`, `e5`, `gte`;
 * `mxbai-embed` and `snowflake-arctic-embed` already carry `embed`) —
 * untyped listings offer them next to the chat models.
 * Mirrors `SPECIALIZED_MODEL_TOKENS` in `crates/core/src/types/ai.rs`; a
 * Rust test pins the two lists together.
 */
const SPECIALIZED_MODEL_TOKENS = [
  'ocr',
  'embed',
  'embedding',
  'rerank',
  'reranker',
  'whisper',
  'parakeet',
  'tts',
  'stt',
  'asr',
  'transcribe',
  'diarize',
  'vad',
  'guard',
  'moderation',
  'minilm',
  'embeddinggemma',
  'bge',
  'e5',
  'gte',
];

/**
 * True when `id` names a specialized (non-generation) model. A token counts
 * only as a whole id token (split on any non-alphanumeric character), so an
 * ordinary chat model name never matches. Mirrors `is_specialized_model` in
 * `crates/core/src/types/ai.rs`.
 *
 * Tokenization order is part of that mirror: split on ASCII alphanumerics
 * FIRST (an explicit `[0-9A-Za-z]` class — no `i` flag, whose Unicode
 * canonicalization is engine-dependent — and never `toLowerCase()` first:
 * JS folds U+212A `K` to ASCII `k`, which would join `KOCR` into one token
 * where Rust sees `ocr`), fold ASCII case AFTER. A shared parity table pins
 * both sides.
 */
export function isSpecializedModelId(id: string): boolean {
  const tokens = id.split(/[^0-9A-Za-z]+/);
  return tokens.some((token) => SPECIALIZED_MODEL_TOKENS.includes(token.toLowerCase()));
}

/**
 * The model a provider switch should select for note generation: the first
 * general-chat model the provider offers — never the alphabetically-first
 * OCR / speech / embedding model. Falls back to the first listed model only
 * when every model is specialized, and to '' when none are offered.
 */
export function pickDefaultGenerationModel(models: { id: string }[]): string {
  return (models.find((m) => !isSpecializedModelId(m.id)) ?? models[0])?.id ?? '';
}

/**
 * Feature-model fields whose stored id is not offered by `models` — the
 * fields a provider switch must clear (empty result = nothing stale).
 * An unset (null) field is never stale.
 */
export function staleFeatureModelFields(
  models: { id: string }[],
  state: Pick<AppConfig, FeatureModelField>
): FeatureModelField[] {
  return FEATURE_MODEL_FIELDS.filter((field) => {
    const value = state[field];
    return value !== null && !models.some((m) => m.id === value);
  });
}
