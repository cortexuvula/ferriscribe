// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, within } from '@testing-library/svelte';
import { afterEach, describe, expect, it, vi } from 'vitest';
import GenerateControls from './GenerateControls.svelte';
import type { Recording } from '../types';
import type { ComponentProps } from 'svelte';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn(async () => []) }));
afterEach(cleanup);

const BUILTIN_PATIENT_UUID = '00000000-0000-0000-0000-000000000001';

const recording = {
  id: 'synthetic-recording', transcript: 'Synthetic transcript', soap_note: null,
  referral: null, letter: null, peer_discussion: null, metadata: null,
} as Recording;
function props(): ComponentProps<typeof GenerateControls> {
  return {
    recording,
    generationState: {
      generating: null,
      generatingRecordingId: null,
      cancelling: false,
      progressStatus: null,
      progress: null,
      error: null,
      errorRecordingId: null,
      lastFailedType: null,
    },
    copyStatus: {}, selectedAudienceId: BUILTIN_PATIENT_UUID, letterType: '',
    audiences: [{ id: BUILTIN_PATIENT_UUID, name: 'Patient', system_prompt: '', user_template: null, is_builtin: true, created_at: '', updated_at: '' }],
    physicianName: '', specialty: '', discussionReason: '',
    onGenerate: vi.fn(), onCancel: vi.fn(), onCopy: vi.fn(), onSpeedRead: vi.fn(), onClearError: vi.fn(),
    onAudienceChange: vi.fn(), onLetterTypeChange: vi.fn(), onPhysicianNameChange: vi.fn(),
    onSpecialtyChange: vi.fn(), onDiscussionReasonChange: vi.fn(),
  };
}

describe('Generation Configure → Operate composition', () => {
  it('shows waiting progress on the matching document and replaces it with streaming stats', async () => {
    const p = props();
    p.generationState.generating = 'soap';
    p.generationState.generatingRecordingId = recording.id;
    p.generationState.progressStatus = 'Waiting — AI server busy (retry 1)';
    const { rerender } = render(GenerateControls, p);
    const row = screen.getByRole('article', { name: 'SOAP note' });
    expect(within(row).getByRole('status').textContent).toContain('Waiting — AI server busy (retry 1)');
    expect(screen.getByRole('button', { name: 'Cancel SOAP note generation' })).toBeTruthy();

    p.generationState = { ...p.generationState, progressStatus: 'Soap: generating', progress: { tokens: 12, elapsed_ms: 1000, tokens_per_second: 12 } };
    await rerender(p);
    expect(within(row).getByRole('status').textContent).toContain('Generating… 12 tokens');
    expect(screen.queryByText(/Waiting — AI server busy/)).toBeNull();

    p.generationState = { ...p.generationState, progress: null, progressStatus: 'Waiting for AI server…' };
    p.recording = { ...recording, id: 'other-recording' };
    await rerender(p);
    expect(screen.queryByText('Waiting for AI server…')).toBeNull();
  });

  it('keeps completed documents together with type-specific preview and actions; never guesses freshness', async () => {
    const p = props();
    p.recording = { ...recording, soap_note: 'Synthetic SOAP', referral: 'Synthetic referral', letter: 'Synthetic letter', peer_discussion: 'Synthetic discussion' };
    render(GenerateControls, p);
    const outputs = screen.getByRole('region', { name: 'Recent output' });
    for (const [title, type, text] of [
      ['SOAP note', 'soap', 'Synthetic SOAP'], ['Referral letter', 'referral', 'Synthetic referral'],
      ['Letter', 'letter', 'Synthetic letter'], ['Peer discussion', 'peer_discussion', 'Synthetic discussion'],
    ]) {
      const row = within(outputs).getByRole('article', { name: title });
      expect(within(row).getByText('Freshness unavailable')).toBeTruthy();
      expect(within(row).queryByText('Current')).toBeNull();
      await fireEvent.click(within(row).getByText('Preview'));
      expect(within(row).getByText(text)).toBeTruthy();
      await fireEvent.click(within(row).getByRole('button', { name: 'Copy' }));
      expect(p.onCopy).toHaveBeenLastCalledWith(type);
      await fireEvent.click(within(row).getByRole('button', { name: 'Speed Read' }));
      expect(p.onSpeedRead).toHaveBeenLastCalledWith(type);
      await fireEvent.click(within(row).getByRole('button', { name: 'Regenerate' }));
      expect(p.onGenerate).toHaveBeenLastCalledWith(type);
    }
  });

  it('shows authoritative per-document stale status without contaminating other output rows', () => {
    const p = props();
    p.recording = { ...recording, soap_note: 'Synthetic SOAP', letter: 'Synthetic letter' };
    p.freshness = { soap: 'stale', letter: 'current' };
    render(GenerateControls, p);
    const soap = screen.getByRole('article', { name: 'SOAP note' });
    expect(within(soap).getByText('Stale')).toBeTruthy();
    expect(within(soap).getByText('Inputs changed. Regenerate before using this output.')).toBeTruthy();
    expect(within(soap).getByRole('button', { name: 'Regenerate' })).toBeTruthy();
    const letter = screen.getByRole('article', { name: 'Letter' });
    expect(within(letter).getByText('Current')).toBeTruthy();
    expect(within(letter).queryByText('Stale')).toBeNull();
  });

  it('shows failure even when a previous draft exists and retries the failed type for the matching recording', async () => {
    const p = props();
    p.recording = { ...recording, letter: 'Previous synthetic letter' };
    p.generationState.error = 'Synthetic provider failure';
    p.generationState.errorRecordingId = recording.id;
    p.generationState.lastFailedType = 'letter';
    // Reproduce the real store contract: clearing an error clears its type.
    p.onClearError = vi.fn(() => { p.generationState.lastFailedType = null; p.generationState.errorRecordingId = null; });
    render(GenerateControls, p);
    expect(screen.getByRole('alert').textContent).toContain('Synthetic provider failure');
    expect(within(screen.getByRole('article', { name: 'Letter' })).getByText('Failed')).toBeTruthy();
    await fireEvent.click(within(screen.getByRole('alert')).getByRole('button', { name: 'Retry' }));
    expect(p.onGenerate).toHaveBeenCalledWith('letter');
  });

  it('keeps progress on the generating row for the matching recording and disables duplicate generation', () => {
    const p = props();
    p.generationState.generating = 'soap';
    p.generationState.generatingRecordingId = recording.id;
    p.generationState.progress = { tokens: 412, elapsed_ms: 20000, tokens_per_second: 20.6 };
    render(GenerateControls, p);
    const row = screen.getByRole('article', { name: 'SOAP note' });
    expect(within(row).getByRole('status').textContent).toContain('412');
    expect((screen.getByRole('button', { name: 'Generating SOAP note…' }) as HTMLButtonElement).disabled).toBe(true);
    expect((within(row).getByRole('button', { name: 'Generating…' }) as HTMLButtonElement).disabled).toBe(true);
  });

  it('does NOT leak spinner, progress, error banner, or Failed badge onto a different recording', () => {
    const p = props();
    p.recording = { ...recording, id: 'patient-b', letter: 'Patient B letter' };
    // Patient A is generating soap AND previously had a letter error — Patient B must see neither.
    p.generationState.generating = 'soap';
    p.generationState.generatingRecordingId = 'patient-a';
    p.generationState.progress = { tokens: 250, elapsed_ms: 10000, tokens_per_second: 25 };
    p.generationState.error = 'Patient A error';
    p.generationState.errorRecordingId = 'patient-a';
    p.generationState.lastFailedType = 'letter';

    render(GenerateControls, p);
    expect(screen.queryByRole('alert')).toBeNull();
    expect(screen.queryByText(/Patient A error/)).toBeNull();
    expect(screen.queryByText(/250/)).toBeNull();
    expect(screen.queryByRole('article', { name: 'SOAP note' })).toBeNull();
    const letterRow = screen.getByRole('article', { name: 'Letter' });
    expect(within(letterRow).queryByText('Failed')).toBeNull();
    // Primary button says "Generate SOAP note" (not "Generating SOAP note…") for Patient B.
    expect(screen.getByRole('button', { name: 'Generate SOAP note' })).toBeTruthy();
  });

  it('exposes Default (Custom / Specialty Prompt) option and clears selectedAudienceId to null', async () => {
    const p = props();
    render(GenerateControls, p);
    await fireEvent.click(screen.getByRole('button', { name: 'Letter' }));
    const select = screen.getByLabelText('Audience') as HTMLSelectElement;
    expect(Array.from(select.options).map((o) => ({ value: o.value, text: o.textContent }))).toEqual([
      { value: '', text: 'Default (Custom / Specialty Prompt)' },
      { value: BUILTIN_PATIENT_UUID, text: 'Patient' },
    ]);
    await fireEvent.change(select, { target: { value: '' } });
    expect(p.onAudienceChange).toHaveBeenCalledWith(null);
  });

  it('anchors SOAP, defers document fields until selected, and separates empty output', async () => {
    const p = props();
    render(GenerateControls, p);
    expect(screen.getByRole('heading', { name: 'Create document' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Generate SOAP note' })).toBeTruthy();
    expect(screen.queryByLabelText('Audience')).toBeNull();
    expect(screen.queryByLabelText('Physician Name')).toBeNull();
    expect(screen.getByRole('heading', { name: 'Recent output' })).toBeTruthy();
    expect(screen.getByText('No documents generated yet.')).toBeTruthy();
    await fireEvent.click(screen.getByRole('button', { name: 'Letter' }));
    expect(screen.getByLabelText('Audience')).toBeTruthy();
    expect(screen.getByLabelText('Purpose')).toBeTruthy();
    expect(screen.queryByLabelText('Physician Name')).toBeNull();
    await fireEvent.click(screen.getByRole('button', { name: 'Generate letter' }));
    expect(p.onGenerate).toHaveBeenCalledWith('letter');
    await fireEvent.click(screen.getByRole('button', { name: 'Peer discussion' }));
    expect(screen.getByLabelText('Physician Name')).toBeTruthy();
    expect(screen.getByLabelText('Specialty')).toBeTruthy();
    expect(screen.getByLabelText('Reason for Discussion')).toBeTruthy();
    expect(screen.queryByLabelText('Audience')).toBeNull();
  });

  it('shows Cancel button with accessible label while generating SOAP and disables while cancelling', async () => {
    const p = props();
    p.generationState.generating = 'soap';
    p.generationState.generatingRecordingId = recording.id;
    const { rerender } = render(GenerateControls, p);

    const cancelBtn = screen.getByRole('button', { name: 'Cancel SOAP note generation' }) as HTMLButtonElement;
    expect(cancelBtn.disabled).toBe(false);
    expect(cancelBtn.textContent?.trim()).toBe('Cancel');

    await fireEvent.click(cancelBtn);
    expect(p.onCancel).toHaveBeenCalledOnce();

    p.generationState = { ...p.generationState, cancelling: true };
    await rerender(p);
    const cancellingBtn = screen.getByRole('button', { name: 'Cancelling SOAP note generation' }) as HTMLButtonElement;
    expect(cancellingBtn.disabled).toBe(true);
    expect(cancellingBtn.textContent?.trim()).toBe('Cancelling…');
  });

  it('exposes Cancel button when regenerating a non-SOAP document even when SOAP is selected, and never leaks across recordings', async () => {
    const p = props();
    p.generationState.generating = 'referral';
    p.generationState.generatingRecordingId = recording.id;
    const { rerender } = render(GenerateControls, p);

    // Default selectedType is 'soap', so the output cancel bar surfaces Cancel for referral.
    const cancelBtn = screen.getByRole('button', { name: 'Cancel referral letter generation' }) as HTMLButtonElement;
    expect(cancelBtn.disabled).toBe(false);
    await fireEvent.click(cancelBtn);
    expect(p.onCancel).toHaveBeenCalledOnce();

    // Switching to another recording hides the Cancel button completely.
    p.recording = { ...recording, id: 'other-patient' };
    await rerender(p);
    expect(screen.queryByRole('button', { name: /cancel/i })).toBeNull();
  });
});
