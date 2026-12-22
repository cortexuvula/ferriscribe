import { describe, it, expect, vi, beforeEach } from 'vitest';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));

import { invoke } from '@tauri-apps/api/core';
import {
  generateSoap,
  generateReferral,
  generateLetter,
  generateLetterFromDocument,
  cancelLetterWriter,
  cancelGeneration,
  generateSynopsis,
  generatePeerDiscussion,
} from './generation';

const invokeMock = vi.mocked(invoke);

beforeEach(() => {
  invokeMock.mockReset();
  invokeMock.mockResolvedValue('');
});

describe('generation api', () => {
  it('generateSoap explicitly null-coalesces optional fields', async () => {
    // Defensive null pattern: Tauri's invoke serializes undefined as omitted,
    // so the wrappers explicitly pass null to map to Rust Option::None
    // regardless of how serde defaults are configured.
    await generateSoap('rec-1');
    expect(invokeMock).toHaveBeenCalledWith('generate_soap', {
      recordingId: 'rec-1',
      template: null,
      context: null,
      patientContext: null,
    });
  });

  it('generateSoap forwards template / context / patientContext when provided', async () => {
    const pc = { medications: [], allergies: [], conditions: [] };
    await generateSoap('rec-1', 'tpl', 'ctx', pc);
    expect(invokeMock).toHaveBeenCalledWith('generate_soap', {
      recordingId: 'rec-1',
      template: 'tpl',
      context: 'ctx',
      patientContext: pc,
    });
  });

  it('generateReferral null-coalesces recipientType + urgency + context', async () => {
    await generateReferral('rec-1');
    expect(invokeMock).toHaveBeenCalledWith('generate_referral', {
      recordingId: 'rec-1',
      recipientType: null,
      urgency: null,
      context: null,
      patientContext: null,
    });
  });

  it('generateReferral forwards context when provided', async () => {
    await generateReferral('rec-1', 'cardiology', 'routine', 'extra context');
    expect(invokeMock).toHaveBeenCalledWith('generate_referral', {
      recordingId: 'rec-1',
      recipientType: 'cardiology',
      urgency: 'routine',
      context: 'extra context',
      patientContext: null,
    });
  });

  it('generateLetter null-coalesces letterType + audienceId + context', async () => {
    await generateLetter('rec-1', 'discharge');
    expect(invokeMock).toHaveBeenCalledWith('generate_letter', {
      recordingId: 'rec-1',
      letterType: 'discharge',
      audienceId: null,
      context: null,
      patientContext: null,
    });
    invokeMock.mockReset();
    invokeMock.mockResolvedValue('');
    await generateLetter('rec-2');
    expect(invokeMock).toHaveBeenCalledWith('generate_letter', {
      recordingId: 'rec-2',
      letterType: null,
      audienceId: null,
      context: null,
      patientContext: null,
    });
  });

  it('generateLetter forwards context when provided', async () => {
    await generateLetter('rec-1', 'discharge', 'aud-1', 'extra context');
    expect(invokeMock).toHaveBeenCalledWith('generate_letter', {
      recordingId: 'rec-1',
      letterType: 'discharge',
      audienceId: 'aud-1',
      context: 'extra context',
      patientContext: null,
    });
  });

  it('generatePeerDiscussion null-coalesces context when omitted', async () => {
    await generatePeerDiscussion('rec-1', 'Dr. Smith', 'Cardiology', 'follow-up');
    expect(invokeMock).toHaveBeenCalledWith('generate_peer_discussion', {
      recordingId: 'rec-1',
      physicianName: 'Dr. Smith',
      specialty: 'Cardiology',
      reason: 'follow-up',
      context: null,
      patientContext: null,
    });
  });

  it('generatePeerDiscussion forwards context when provided', async () => {
    await generatePeerDiscussion('rec-1', 'Dr. Smith', 'Cardiology', 'follow-up', 'extra context');
    expect(invokeMock).toHaveBeenCalledWith('generate_peer_discussion', {
      recordingId: 'rec-1',
      physicianName: 'Dr. Smith',
      specialty: 'Cardiology',
      reason: 'follow-up',
      context: 'extra context',
      patientContext: null,
    });
  });

  it('generateSynopsis passes only recordingId', async () => {
    await generateSynopsis('rec-1');
    expect(invokeMock).toHaveBeenCalledWith('generate_synopsis', { recordingId: 'rec-1' });
  });

  it('generateLetterFromDocument null-coalesces optional fields', async () => {
    await generateLetterFromDocument('source doc');
    expect(invokeMock).toHaveBeenCalledWith('generate_letter_from_document', {
      documentText: 'source doc',
      recipient: null,
      letterType: null,
      tone: null,
      reLine: null,
      userInstructions: null,
    });
  });

  it('cancelLetterWriter invokes cancel_letter_writer and returns boolean', async () => {
    invokeMock.mockResolvedValueOnce(true);
    const cancelled = await cancelLetterWriter();
    expect(invokeMock).toHaveBeenCalledWith('cancel_letter_writer');
    expect(cancelled).toBe(true);
  });

  it('cancelGeneration invokes cancel_generation with recordingId and returns boolean', async () => {
    invokeMock.mockResolvedValueOnce(true);
    const cancelled = await cancelGeneration('rec-1');
    expect(invokeMock).toHaveBeenCalledWith('cancel_generation', { recordingId: 'rec-1' });
    expect(cancelled).toBe(true);
  });
});
