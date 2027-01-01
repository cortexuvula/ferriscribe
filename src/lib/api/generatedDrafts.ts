import { invokeWithOfflineHandling } from './invokeWithOfflineHandling';

/**
 * Stage17 E2 conflict-draft lifecycle API (W1).
 *
 * Generation numbers cross the wire as canonical DECIMAL STRINGS
 * (selected-e2-runtime-contract §4.2) — parse with BigInt when comparing,
 * never as float.
 */

export type DraftLifecycle = 'unapplied' | 'applied' | 'dismissed' | 'preservation_failed';

export interface DraftSummary {
  draftId: string;
  jobId: string;
  recordingId: string;
  field: string;
  docType: string;
  bodyPreview: string;
  conflictReason: string;
  lifecycleState: DraftLifecycle;
  /** 'db' — persisted encrypted draft; 'retry_memory' — unpersisted session entry. */
  source: 'db' | 'retry_memory';
  createdAt: string;
  resolvedAt: string | null;
  capturedTargetGeneration: string;
  observedTargetGeneration: string;
  providerName: string;
  modelName: string;
}

export interface DraftDetail {
  draftId: string;
  jobId: string;
  recordingId: string;
  incarnation: string;
  field: string;
  docType: string;
  body: string;
  boundMetadataJson: string;
  capturedTargetGeneration: string;
  capturedInputsJson: string;
  observedTargetGeneration: string;
  providerName: string;
  modelName: string;
  conflictReason: string;
  lifecycleState: DraftLifecycle;
  createdAt: string;
  resolvedAt: string | null;
  appliedOperationId: string | null;
  appliedResultGeneration: string | null;
  deviceLocalNotice: string;
}

export interface ApplyDraftRequest {
  draftId: string;
  expectedRecordingId: string;
  expectedIncarnation: string;
  expectedField: string;
  /** Canonical decimal string — never a JS number (precision loss past 2^53). */
  expectedGeneration: string;
  /** Caller-minted apply identity: an exact replay is idempotent. */
  operationId?: string;
}

export type ApplyDraftResult =
  | { status: 'applied'; operationId: string; resultGeneration: string }
  | { status: 'replayed'; operationId: string; resultGeneration: string }
  | { status: 'conflict'; message: string; currentGeneration: string }
  | { status: 'error'; message: string };

export async function listGeneratedDrafts(
  recordingId: string,
  includeResolved = false,
): Promise<DraftSummary[]> {
  return invokeWithOfflineHandling('list_generated_drafts', {
    recordingId,
    includeResolved,
  });
}

export async function getGeneratedDraft(draftId: string): Promise<DraftDetail> {
  return invokeWithOfflineHandling('get_generated_draft', { draftId });
}

export async function applyGeneratedDraft(request: ApplyDraftRequest): Promise<ApplyDraftResult> {
  return invokeWithOfflineHandling('apply_generated_draft', {
    request: {
      draftId: request.draftId,
      expectedRecordingId: request.expectedRecordingId,
      expectedIncarnation: request.expectedIncarnation,
      expectedField: request.expectedField,
      expectedGeneration: request.expectedGeneration,
      operationId: request.operationId ?? null,
    },
  });
}

export async function dismissGeneratedDraft(draftId: string): Promise<string> {
  return invokeWithOfflineHandling('dismiss_generated_draft', {
    request: { draftId },
  });
}

export async function retryPreserveGeneratedDraft(jobId: string): Promise<DraftDetail> {
  return invokeWithOfflineHandling('retry_preserve_generated_draft', {
    request: { jobId },
  });
}

export async function discardRetryGeneratedDraft(jobId: string): Promise<boolean> {
  return invokeWithOfflineHandling('discard_retry_generated_draft', {
    request: { jobId },
  });
}

/** Acknowledge a producer publication rendezvous (frontend responder). */
export async function ackProducerPublishRendezvous(
  nonce: string,
  sessionId: string,
  clean: boolean,
  hasUnresolvedLocalWork: boolean,
): Promise<boolean> {
  return invokeWithOfflineHandling('ack_producer_publish_rendezvous', {
    nonce,
    sessionId,
    clean,
    hasUnresolvedLocalWork,
  });
}
