import { describe, it, expect, vi, beforeEach } from 'vitest';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));

import { invoke } from '@tauri-apps/api/core';
import { exportPdf, exportDocx, exportFhir, exportAudio } from './export';

const invokeMock = vi.mocked(invoke);

beforeEach(() => {
  invokeMock.mockReset();
  invokeMock.mockResolvedValue([]);
});

describe('export api', () => {
  it('exportPdf passes recordingId + exportType and optional filePath', async () => {
    await exportPdf('rec-1', 'soap');
    expect(invokeMock).toHaveBeenLastCalledWith('export_pdf', {
      recordingId: 'rec-1',
      exportType: 'soap',
    });

    await exportPdf('rec-2', 'synopsis', '/tmp/synopsis.pdf');
    expect(invokeMock).toHaveBeenLastCalledWith('export_pdf', {
      recordingId: 'rec-2',
      exportType: 'synopsis',
      filePath: '/tmp/synopsis.pdf',
    });

    await exportPdf('rec-3', 'peer_discussion', '/tmp/peer.pdf');
    expect(invokeMock).toHaveBeenLastCalledWith('export_pdf', {
      recordingId: 'rec-3',
      exportType: 'peer_discussion',
      filePath: '/tmp/peer.pdf',
    });
  });

  it('exportDocx supports all five export types and optional filePath', async () => {
    await exportDocx('rec-1', 'referral');
    expect(invokeMock).toHaveBeenLastCalledWith('export_docx', {
      recordingId: 'rec-1',
      exportType: 'referral',
    });

    await exportDocx('rec-2', 'letter');
    expect(invokeMock).toHaveBeenLastCalledWith('export_docx', {
      recordingId: 'rec-2',
      exportType: 'letter',
    });

    await exportDocx('rec-3', 'synopsis', '/tmp/synopsis.docx');
    expect(invokeMock).toHaveBeenLastCalledWith('export_docx', {
      recordingId: 'rec-3',
      exportType: 'synopsis',
      filePath: '/tmp/synopsis.docx',
    });

    await exportDocx('rec-4', 'peer_discussion', '/tmp/peer.docx');
    expect(invokeMock).toHaveBeenLastCalledWith('export_docx', {
      recordingId: 'rec-4',
      exportType: 'peer_discussion',
      filePath: '/tmp/peer.docx',
    });
  });

  it('exportFhir passes recordingId and optional filePath', async () => {
    await exportFhir('rec-1');
    expect(invokeMock).toHaveBeenLastCalledWith('export_fhir', { recordingId: 'rec-1' });

    await exportFhir('rec-1', '/tmp/bundle.json');
    expect(invokeMock).toHaveBeenLastCalledWith('export_fhir', {
      recordingId: 'rec-1',
      filePath: '/tmp/bundle.json',
    });
  });

  it('exportAudio passes recordingId + filePath', async () => {
    await exportAudio('rec-1', '/tmp/visit.wav');
    expect(invokeMock).toHaveBeenLastCalledWith('export_audio', {
      recordingId: 'rec-1',
      filePath: '/tmp/visit.wav',
    });
  });
});
