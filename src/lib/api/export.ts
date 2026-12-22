import { invoke } from '@tauri-apps/api/core';

export type DocumentExportType =
  | 'soap'
  | 'referral'
  | 'letter'
  | 'synopsis'
  | 'peer_discussion';

export async function exportPdf(
  recordingId: string,
  exportType: DocumentExportType,
  filePath?: string,
): Promise<number[]> {
  const args: Record<string, unknown> = { recordingId, exportType };
  if (filePath !== undefined) args.filePath = filePath;
  return invoke('export_pdf', args);
}

export async function exportDocx(
  recordingId: string,
  exportType: DocumentExportType,
  filePath?: string,
): Promise<number[]> {
  const args: Record<string, unknown> = { recordingId, exportType };
  if (filePath !== undefined) args.filePath = filePath;
  return invoke('export_docx', args);
}

export async function exportFhir(recordingId: string, filePath?: string): Promise<number[]> {
  const args: Record<string, unknown> = { recordingId };
  if (filePath !== undefined) args.filePath = filePath;
  return invoke('export_fhir', args);
}

/** Export the recording's audio as a standard 16-bit PCM WAV file. */
export async function exportAudio(recordingId: string, filePath: string): Promise<void> {
  await invoke('export_audio', { recordingId, filePath });
}
