import { invoke } from '@tauri-apps/api/core';
import { invokeWithOfflineHandling } from './invokeWithOfflineHandling';

/**
 * Stage17 E2 (W1): standalone STT returns a TYPED outcome, not a bare
 * string. `outcome === 'applied'` is the only success; `draft_retained` kept
 * the clinician text and saved the transcript as an encrypted draft, and
 * `preservation_failed` holds the transcript in session retry memory. No
 * caller may treat text as success or fire a chime for a non-applied result.
 */
export interface TranscribeResponse {
  text: string;
  outcome: 'applied' | 'draft_retained' | 'preservation_failed';
  draftId?: string | null;
  jobId?: string | null;
  conflictReason?: string | null;
}

export async function transcribeRecording(
  recordingId: string,
  language?: string,
  diarize?: boolean
): Promise<TranscribeResponse> {
  return invokeWithOfflineHandling('transcribe_recording', {
    recordingId,
    language: language ?? null,
    diarize: diarize ?? null,
  });
}

export async function listSttProviders(): Promise<[string, boolean][]> {
  return invoke('list_stt_providers');
}