import { invoke } from '@tauri-apps/api/core';
import { invokeWithOfflineHandling } from './invokeWithOfflineHandling';
import type { PatientContext } from '../types';

/** Stage17 E2 typed pipeline result (W1): `applied` only when the final
 * stage auto-applied cleanly; non-applied outcomes carry the draft/job id
 * for review/retry — never a bare text "success". */
export interface PipelineResult {
  outcome: 'applied' | 'draft_retained' | 'preservation_failed';
  stage: string;
  text: string;
  draftId?: string;
  jobId?: string;
  conflictReason?: string;
}

export async function processRecording(
  recordingId: string,
  context?: string,
  template?: string,
  patientContext?: PatientContext,
): Promise<PipelineResult> {
  return invokeWithOfflineHandling('process_recording', {
    recordingId,
    context: context ?? null,
    template: template ?? null,
    patientContext: patientContext ?? null,
  });
}

export async function cancelPipeline(recordingId: string): Promise<boolean> {
  return invoke('cancel_pipeline', { recordingId });
}
