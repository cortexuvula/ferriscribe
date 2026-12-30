import { invoke } from '@tauri-apps/api/core';
import { invokeWithOfflineHandling } from './invokeWithOfflineHandling';
import type { PatientContext } from '../types';

/** Progress payload emitted on the `letter-writer-progress` Tauri event. */
export interface LetterWriterProgressPayload {
  phase: 'streaming' | 'thinking' | 'waiting' | 'completed' | 'cancelled' | 'error';
  statusMessage?: string;
  tokensGenerated?: number;
  thinkingTokens?: number;
  elapsedMs?: number;
}

/**
 * Stage17 E2 typed producer outcome (W1): `"applied"` only when the output
 * auto-applied cleanly. `draft_retained` kept the clinician text and
 * stored the output as an encrypted draft (draftId); `preservation_failed`
 * could not persist and holds the output in session retry memory (jobId).
 * No caller treats a non-applied outcome as a success.
 */
export interface GenerationOutcome {
  outcome: 'applied' | 'draft_retained' | 'preservation_failed';
  text: string;
  draftId?: string;
  jobId?: string;
  conflictReason?: string;
}

export async function generateSoap(
  recordingId: string,
  template?: string,
  context?: string,
  patientContext?: PatientContext,
): Promise<GenerationOutcome> {
  // Tauri omits undefined fields from the payload, so explicitly pass null
  // for optional parameters to ensure they map to Rust Option::None
  return invokeWithOfflineHandling('generate_soap', {
    recordingId,
    template: template ?? null,
    context: context ?? null,
    patientContext: patientContext ?? null,
  });
}

export async function generateReferral(
  recordingId: string,
  recipientType?: string,
  urgency?: string,
  context?: string,
  patientContext?: PatientContext,
): Promise<GenerationOutcome> {
  return invokeWithOfflineHandling('generate_referral', {
    recordingId,
    recipientType: recipientType ?? null,
    urgency: urgency ?? null,
    context: context ?? null,
    patientContext: patientContext ?? null,
  });
}

export async function generateLetter(
  recordingId: string,
  letterType?: string,
  audienceId?: string,
  context?: string,
  patientContext?: PatientContext,
): Promise<GenerationOutcome> {
  return invokeWithOfflineHandling('generate_letter', {
    recordingId,
    letterType: letterType ?? null,
    audienceId: audienceId ?? null,
    context: context ?? null,
    patientContext: patientContext ?? null,
  });
}

/**
 * Standalone Letter Writer: draft a letter from already-extracted document text
 * (typically OCR'd by `ocrDocuments`) plus optional structured fields and
 * freeform writer's instructions. Not tied to a recording; result is ephemeral.
 */
export async function generateLetterFromDocument(
  documentText: string,
  opts: {
    recipient?: string;
    letterType?: string;
    tone?: string;
    reLine?: string;
    userInstructions?: string;
  } = {},
): Promise<string> {
  return invokeWithOfflineHandling('generate_letter_from_document', {
    documentText,
    recipient: opts.recipient ?? null,
    letterType: opts.letterType ?? null,
    tone: opts.tone ?? null,
    reLine: opts.reLine ?? null,
    userInstructions: opts.userInstructions ?? null,
  });
}

/** Cancel an in-flight standalone Letter Writer generation. Returns true if a running request was cancelled. */
export async function cancelLetterWriter(): Promise<boolean> {
  return invoke<boolean>('cancel_letter_writer');
}

/** Cancel an in-flight recording document generation (SOAP, referral, letter, synopsis, or peer discussion).
 *  Returns true if a running generation for `recordingId` was cancelled, or false if none was active. */
export async function cancelGeneration(recordingId: string): Promise<boolean> {
  return invoke<boolean>('cancel_generation', { recordingId });
}

export async function generateSynopsis(
  recordingId: string
): Promise<GenerationOutcome> {
  return invokeWithOfflineHandling('generate_synopsis', { recordingId });
}

export async function generatePeerDiscussion(
  recordingId: string,
  physicianName: string,
  specialty: string,
  reason: string,
  context?: string,
  patientContext?: PatientContext,
): Promise<GenerationOutcome> {
  return invokeWithOfflineHandling('generate_peer_discussion', {
    recordingId,
    physicianName,
    specialty,
    reason,
    context: context ?? null,
    patientContext: patientContext ?? null,
  });
}

// ── Generation freshness ─────────────────────────────────────────────────────

/** Per-type freshness verdict from the backend. PHI-free by contract. */
export interface FreshnessVerdict {
  status: 'fresh' | 'stale' | 'unknown';
  reasons: string[];
}

export interface FreshnessReport {
  soap: FreshnessVerdict;
  referral: FreshnessVerdict;
  letter: FreshnessVerdict;
  peer_discussion: FreshnessVerdict;
}

/**
 * Live document inputs for freshness — mirrors the generate commands'
 * parameters. Rust builds the canonical effective-input digest from these
 * plus current settings; the frontend never computes digests.
 */
export interface CurrentDocInputs {
  context?: string | null;
  patientContext?: PatientContext | null;
  template?: string | null;
  letterType?: string | null;
  audienceId?: string | null;
  recipientType?: string | null;
  urgency?: string | null;
  physicianName?: string | null;
  specialty?: string | null;
  reason?: string | null;
}

/** Read-only freshness verdicts for the four surfaced document types. */
export async function getGenerationFreshness(
  recordingId: string,
  inputs: CurrentDocInputs,
): Promise<FreshnessReport> {
  return invokeWithOfflineHandling('get_generation_freshness', {
    recordingId,
    inputs,
  });
}
