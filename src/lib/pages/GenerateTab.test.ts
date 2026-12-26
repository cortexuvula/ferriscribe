// @vitest-environment jsdom
/** Production components and stores, mocked only at Tauri / local OS boundaries.
 * These synthetic UI tests do NOT prove the missing backend freshness contract.
 */
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { writeText } from '@tauri-apps/plugin-clipboard-manager';
import GenerateTab from './GenerateTab.svelte';
import { recordings } from '../stores/recordings.svelte';
import { generation } from '../stores/generation.svelte';
import { letterAudiences } from '../stores/letterAudiences.svelte';
import { generatedDrafts } from '../stores/generatedDrafts.svelte';
import { toasts } from '../stores/toasts.svelte';
import { rsvp } from '../stores/rsvp.svelte';
import { settings } from '../stores/settings.svelte';
import type { Recording } from '../types';
import type { FreshnessReport, FreshnessVerdict } from '../api/generation';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/webview', () => ({ getCurrentWebview: () => ({ onDragDropEvent: vi.fn(async () => () => {}) }) }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock('@tauri-apps/plugin-clipboard-manager', () => ({ writeText: vi.fn(async () => {}) }));
vi.mock('@tauri-apps/plugin-dialog', () => ({ open: vi.fn(async () => null) }));
vi.mock('../utils/notificationSound', () => ({ playSoapCompleteChime: vi.fn() }));

function fixture(id = 'synthetic-a'): Recording {
  return {
    id, filename: `${id}.wav`, transcript: 'Synthetic transcript', soap_note: null,
    referral: null, letter: null, peer_discussion: null, chat: null, patient_name: null,
    audio_path: '/synthetic/not-read.wav', duration_seconds: null, file_size_bytes: null,
    stt_provider: null, ai_provider: null, tags: [], status: { status: 'pending' }, created_at: '', metadata: null,
  };
}
let saved: Recording;
beforeEach(() => {
  vi.clearAllMocks();
  saved = fixture();
  recordings.selectedRecording = saved;
  recordings.loading = false;
  generation.finish(); generation.clearError();
  settings.state.soap_notification_sound = false;
  vi.mocked(invoke).mockImplementation(async (command, args) => {
    if (command === 'get_recording') return saved;
    if (command === 'get_generation_freshness') return { soap: { status: 'unknown', reasons: ['missing_provenance'] } };
    if (command === 'generate_soap') {
      saved = { ...saved, soap_note: 'Synthetic generated SOAP', metadata: { context: (args as { context: string }).context } };
      // Stage17 E2 typed outcome wire shape (W1): the page distinguishes
      // applied / draft_retained / preservation_failed.
      return { outcome: 'applied', text: saved.soap_note };
    }
    if (command.startsWith('generate_')) {
      return { outcome: 'applied', text: 'Synthetic generated output' };
    }
    return [];
  });
});
afterEach(() => { cleanup(); vi.restoreAllMocks(); });

async function showNotes() {
  if (!screen.queryByLabelText('Notes')) await fireEvent.click(screen.getByRole('button', { name: /Additional Context/ }));
  return screen.getByLabelText('Notes');
}

describe('Generation workspace production page', () => {
  it('shows loading separately from empty, with navigation recovery', async () => {
    recordings.selectedRecording = null;
    recordings.loading = true;
    const navigate = vi.fn();
    render(GenerateTab, { onNavigateRecordings: navigate });
    expect(screen.getByRole('status').textContent).toContain('Loading recordings');
    expect(screen.queryByRole('button', { name: 'Go to Recordings' })).toBeNull();
    recordings.loading = false;
    await waitFor(() => expect(screen.getByRole('button', { name: 'Go to Recordings' })).toBeTruthy());
    await fireEvent.click(screen.getByRole('button', { name: 'Go to Recordings' }));
    expect(navigate).toHaveBeenCalledOnce();
  });

  it('starts optional context collapsed but expands saved active context and summarizes it when collapsed', async () => {
    const view = render(GenerateTab);
    expect(screen.queryByLabelText('Notes')).toBeNull();
    view.unmount();
    recordings.selectedRecording = { ...saved, metadata: { context: 'Synthetic notes', patient_context: { medications: ['Synthetic medication'], allergies: [], conditions: [] } } };
    render(GenerateTab);
    await waitFor(() => expect((screen.getByLabelText('Notes') as HTMLTextAreaElement).value).toBe('Synthetic notes'));
    await fireEvent.click(screen.getByRole('button', { name: /Additional Context/ }));
    expect(screen.queryByLabelText('Notes')).toBeNull();
    expect(screen.getByText('Included: medications, notes')).toBeTruthy();
  });

  it('sends partial freeform edits with structured context intact and preserves edits through output refresh', async () => {
    recordings.selectedRecording = { ...saved, metadata: { context: 'Synthetic note alpha', patient_context: { medications: ['Synthetic medication'], allergies: [], conditions: [] } } };
    render(GenerateTab);
    const notes = await showNotes();
    await fireEvent.input(notes, { target: { value: 'Synthetic note beta' } });
    await fireEvent.click(screen.getByRole('button', { name: 'Generate SOAP note' }));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith('generate_soap', {
      recordingId: 'synthetic-a', template: null,
      // F1/F2 contract: the freeform context carries ONLY notes (+ OCR);
      // structured lists travel via patientContext — Rust folds both into
      // the prompt and the digest.
      context: 'Synthetic note beta',
      patientContext: { patient_name: null, prior_soap_notes: [], medications: ['Synthetic medication'], allergies: [], conditions: [] },
    }));
    await waitFor(() => expect(screen.getByRole('article', { name: 'SOAP note' })).toBeTruthy());
    expect((screen.getByLabelText('Notes') as HTMLTextAreaElement).value).toBe('Synthetic note beta');
    await waitFor(() => expect(screen.getByText('Freshness unavailable')).toBeTruthy());
  });

  it('resets recording-specific context on switch and reloads saved context on return', async () => {
    const a = { ...saved, metadata: { context: 'Saved synthetic A' } };
    recordings.selectedRecording = a;
    render(GenerateTab);
    await fireEvent.input(await showNotes(), { target: { value: 'Unsaved synthetic A' } });
    recordings.selectedRecording = fixture('synthetic-b');
    await waitFor(() => expect(screen.queryByLabelText('Notes')).toBeNull());
    expect((await showNotes() as HTMLTextAreaElement).value).toBe('');
    recordings.selectedRecording = a;
    await waitFor(() => expect((screen.getByLabelText('Notes') as HTMLTextAreaElement).value).toBe('Saved synthetic A'));
  });

  it('validates the effective 50,000 character limit without invoking generation, and retries after trimming', async () => {
    render(GenerateTab);
    await fireEvent.input(await showNotes(), { target: { value: 'x'.repeat(50_001) } });
    await fireEvent.click(screen.getByRole('button', { name: 'Generate SOAP note' }));
    expect(screen.getByRole('alert').textContent).toContain('50,001');
    expect(vi.mocked(invoke).mock.calls.some(([cmd]) => cmd.startsWith('generate_'))).toBe(false);
    await fireEvent.input(screen.getByLabelText('Notes'), { target: { value: 'Short synthetic context' } });
    await fireEvent.click(within(screen.getByRole('alert')).getByRole('button', { name: 'Retry' }));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith('generate_soap', expect.objectContaining({ context: 'Short synthetic context' })));
  });

  it('copies and speed-reads peer discussion rather than falling through to letter', async () => {
    recordings.selectedRecording = { ...saved, letter: 'Synthetic letter text', peer_discussion: 'Synthetic discussion text' };
    const speed = vi.spyOn(rsvp, 'openGeneric');
    render(GenerateTab);
    const row = screen.getByRole('article', { name: 'Peer discussion' });
    await fireEvent.click(within(row).getByRole('button', { name: 'Copy' }));
    expect(writeText).toHaveBeenCalledWith('Synthetic discussion text');
    await fireEvent.click(within(row).getByRole('button', { name: 'Speed Read' }));
    expect(speed).toHaveBeenCalledWith('Synthetic discussion text', 'peer_discussion');
  });
});

describe('Freshness request-scoped invalidation (repo-auditor race cases)', () => {
  /** Deferred freshness responses: each get_generation_freshness call returns a
   * promise the test resolves manually, so response ordering is deterministic. */
  function deferredFreshnessQueue() {
    const pending: { resolve: (report: FreshnessReport) => void }[] = [];
    vi.mocked(invoke).mockImplementation(async (command) => {
      if (command === 'get_generation_freshness') {
        let resolve!: (report: FreshnessReport) => void;
        const response = new Promise<FreshnessReport>((res) => (resolve = res));
        pending.push({ resolve });
        return response;
      }
      if (command === 'get_recording') return saved;
      if (command === 'generate_soap') {
        saved = { ...saved, soap_note: 'Synthetic regenerated SOAP' };
        return saved.soap_note;
      }
      if (command.startsWith('generate_')) return 'Synthetic generated output';
      return [];
    });
    return pending;
  }

  const freshnessCalls = () =>
    vi.mocked(invoke).mock.calls.filter(([cmd]) => cmd === 'get_generation_freshness');

  /** Metadata-only report: status/reasons, never document content. */
  const report = (status: FreshnessVerdict['status']): FreshnessReport => {
    const verdict = { status, reasons: status === 'stale' ? ['inputs_changed'] : [] };
    return { soap: verdict, referral: verdict, letter: verdict, peer_discussion: verdict };
  };

  const flushMicrotasks = () => new Promise<void>((resolve) => setTimeout(resolve, 25));

  it('drops a late freshness response for recording A arriving after the user switched to recording B', async () => {
    const pending = deferredFreshnessQueue();
    recordings.selectedRecording = { ...saved, letter: 'Synthetic letter A' };
    render(GenerateTab);
    await waitFor(() => expect(freshnessCalls()).toHaveLength(1));
    expect(freshnessCalls()[0]?.[1]).toMatchObject({ recordingId: 'synthetic-a' });

    // User switches recordings BEFORE A's freshness response arrives.
    recordings.selectedRecording = { ...fixture('synthetic-b'), letter: 'Synthetic letter B' };
    await waitFor(() => expect(freshnessCalls()).toHaveLength(2));
    expect(freshnessCalls()[1]?.[1]).toMatchObject({ recordingId: 'synthetic-b' });

    // A's response resolves LAST — it must be dropped, never painted onto B's row.
    pending[0].resolve(report('stale'));
    await flushMicrotasks();
    const row = screen.getByRole('article', { name: 'Letter' });
    expect(within(row).queryByText('Stale')).toBeNull();
    expect(within(row).getByText('Checking freshness…')).toBeTruthy();

    // B's own response still applies normally.
    pending[1].resolve(report('fresh'));
    await waitFor(() => expect(within(row).getByText('Current')).toBeTruthy());
    expect(within(row).queryByText('Stale')).toBeNull();
  });

  it('drops an older freshness response that arrives after a completed generation superseded it', async () => {
    const pending = deferredFreshnessQueue();
    saved = { ...saved, soap_note: 'Synthetic SOAP v1' };
    recordings.selectedRecording = saved;
    render(GenerateTab);
    // Pre-generation freshness check is in flight (deferred, unresolved).
    await waitFor(() => expect(freshnessCalls()).toHaveLength(1));

    await fireEvent.click(screen.getByRole('button', { name: 'Generate SOAP note' }));
    // Generation completing bumps the freshness revision and issues a new check.
    await waitFor(() => expect(freshnessCalls()).toHaveLength(2), { timeout: 3000 });

    // The pre-generation response resolves late — computed against the old row,
    // so its 'stale' verdict must be dropped in favor of the newer request.
    pending[0].resolve(report('stale'));
    await flushMicrotasks();
    const row = screen.getByRole('article', { name: 'SOAP note' });
    expect(within(row).queryByText('Stale')).toBeNull();
    expect(within(row).getByText('Checking freshness…')).toBeTruthy();

    pending[1].resolve(report('fresh'));
    // The post-generation selectRecording() replaces the recording object,
    // legitimately re-running the effect once more and superseding request
    // 2 with request 3 — resolve every remaining deferred as the newest
    // state; the assertion is that the late STALE verdict stayed dropped
    // and the current inputs read Current.
    for (const p of pending.slice(2)) p.resolve(report('fresh'));
    await waitFor(() => expect(within(row).getByText('Current')).toBeTruthy());
    expect(within(row).queryByText('Stale')).toBeNull();
  });
});

describe('Letter audience selection, deletion revalidation & cross-recording isolation regressions', () => {
  const BUILTIN_PATIENT_UUID = '00000000-0000-0000-0000-000000000001';
  const CUSTOM_AUDIENCE_UUID = '22222222-2222-2222-2222-222222222222';

  const patientAudience = {
    id: BUILTIN_PATIENT_UUID,
    name: 'Patient',
    system_prompt: 'Patient prompt',
    user_template: null,
    is_builtin: true,
    created_at: '',
    updated_at: '',
  };
  const customAudience = {
    id: CUSTOM_AUDIENCE_UUID,
    name: 'Employer',
    system_prompt: 'Employer prompt',
    user_template: null,
    is_builtin: false,
    created_at: '',
    updated_at: '',
  };

  it('defaults to built-in Patient by UUID, allows selecting Default (null), and resets deleted audience IDs', async () => {
    vi.mocked(invoke).mockImplementation(async (command) => {
      if (command === 'list_letter_audiences') return [patientAudience, customAudience];
      if (command === 'delete_letter_audience') return undefined;
      if (command === 'get_recording') return saved;
      if (command === 'get_generation_freshness') {
        return {
          soap: { status: 'unknown', reasons: [] },
          referral: { status: 'unknown', reasons: [] },
          letter: { status: 'unknown', reasons: [] },
          peer_discussion: { status: 'unknown', reasons: [] },
        };
      }
      if (command === 'generate_letter') return { outcome: 'applied', text: 'Letter body' };
      return [];
    });

    render(GenerateTab);
    await fireEvent.click(screen.getByRole('button', { name: 'Letter' }));
    const select = screen.getByLabelText('Audience') as HTMLSelectElement;

    // Auto-selects built-in Patient UUID (not stale 'builtin-patient').
    await waitFor(() => expect(select.value).toBe(BUILTIN_PATIENT_UUID));

    // User selects "Default (Custom / Specialty Prompt)" -> stays null, never snaps back to Patient.
    await fireEvent.change(select, { target: { value: '' } });
    await waitFor(() => expect(select.value).toBe(''));
    await fireEvent.click(screen.getByRole('button', { name: 'Generate letter' }));
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith(
        'generate_letter',
        expect.objectContaining({ audienceId: null }),
      ),
    );

    // User selects custom audience, then deletes it via store -> resets cleanly to '' (null).
    await fireEvent.change(select, { target: { value: CUSTOM_AUDIENCE_UUID } });
    expect(select.value).toBe(CUSTOM_AUDIENCE_UUID);

    await letterAudiences.delete(CUSTOM_AUDIENCE_UUID);
    await waitFor(() => expect(select.value).toBe(''));

    await fireEvent.click(screen.getByRole('button', { name: 'Generate letter' }));
    await waitFor(() => {
      const letterCalls = vi.mocked(invoke).mock.calls.filter(([c]) => c === 'generate_letter');
      expect(letterCalls[letterCalls.length - 1]?.[1]).toMatchObject({ audienceId: null });
    });
  });

  it('scopes generation spinner/error to Patient A and guards draft_retained reload when switched to Patient B', async () => {
    let resolveGenerate!: (val: unknown) => void;
    const loadDraftsSpy = vi.spyOn(generatedDrafts, 'load');
    const toastErrorSpy = vi.spyOn(toasts, 'error');

    const recA: Recording = { ...fixture('patient-a'), patient_name: 'Alice A' };
    const recB: Recording = { ...fixture('patient-b'), patient_name: 'Bob B' };
    recordings.selectedRecording = recA;

    vi.mocked(invoke).mockImplementation(async (command) => {
      if (command === 'generate_soap') {
        return new Promise((res) => (resolveGenerate = res));
      }
      if (command === 'get_recording') return recA;
      if (command === 'get_generation_freshness') {
        return {
          soap: { status: 'unknown', reasons: [] },
          referral: { status: 'unknown', reasons: [] },
          letter: { status: 'unknown', reasons: [] },
          peer_discussion: { status: 'unknown', reasons: [] },
        };
      }
      return [];
    });

    render(GenerateTab);
    await fireEvent.click(screen.getByRole('button', { name: 'Generate SOAP note' }));
    await waitFor(() => expect(screen.getByRole('button', { name: 'Generating SOAP note…' })).toBeTruthy());

    // Switch to Patient B mid-generation: Patient B must NOT show Patient A's spinner.
    recordings.selectedRecording = recB;
    await waitFor(() => expect(screen.getByText('for Bob B')).toBeTruthy());
    expect(screen.queryByRole('button', { name: 'Generating SOAP note…' })).toBeNull();
    expect(screen.getByRole('button', { name: 'Generate SOAP note' })).toBeTruthy();

    loadDraftsSpy.mockClear();

    // Patient A completes with draft_retained while viewing Patient B:
    // must NOT reload Patient B's generatedDrafts, and toast must name Alice A.
    resolveGenerate({ outcome: 'draft_retained', text: 'Draft A', draftId: 'draft-1' });
    await waitFor(() =>
      expect(toastErrorSpy).toHaveBeenCalledWith(expect.stringContaining('Alice A')),
    );
    expect(loadDraftsSpy).not.toHaveBeenCalled();

    // Now test error isolation: error on Patient A must not show on Patient B.
    generation.startGenerating('letter', 'patient-a');
    generation.setError('Model timeout on A', 'patient-a');
    expect(screen.queryByRole('alert')).toBeNull();

    // Switching back to Patient A reveals Patient A's error banner.
    recordings.selectedRecording = recA;
    await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('Model timeout on A'));
  });

  it('cancels an in-flight generation via cancel_generation without showing an error alert or toast and preserves prior output', async () => {
    let rejectGenerate!: (err: unknown) => void;
    const toastErrorSpy = vi.spyOn(toasts, 'error');
    const toastSuccessSpy = vi.spyOn(toasts, 'success');

    saved = { ...fixture('rec-cancel'), soap_note: 'Prior saved SOAP note' };
    recordings.selectedRecording = saved;

    vi.mocked(invoke).mockImplementation(async (command) => {
      if (command === 'generate_soap') {
        return new Promise((_res, rej) => (rejectGenerate = rej));
      }
      if (command === 'cancel_generation') return true;
      if (command === 'get_recording') return saved;
      if (command === 'get_generation_freshness') {
        return {
          soap: { status: 'unknown', reasons: [] },
          referral: { status: 'unknown', reasons: [] },
          letter: { status: 'unknown', reasons: [] },
          peer_discussion: { status: 'unknown', reasons: [] },
        };
      }
      return [];
    });

    render(GenerateTab);
    await fireEvent.click(screen.getByRole('button', { name: 'Generate SOAP note' }));
    const cancelBtn = await screen.findByRole('button', { name: 'Cancel SOAP note generation' });

    await fireEvent.click(cancelBtn);
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith('cancel_generation', { recordingId: 'rec-cancel' }),
    );

    // Backend aborts the stream and rejects with structured AppError::Cancelled.
    rejectGenerate({ kind: 'Cancelled', message: 'Operation cancelled' });

    // UI returns cleanly to idle with NO error banner/toast and prior SOAP preserved.
    await waitFor(() =>
      expect((screen.getByRole('button', { name: 'Generate SOAP note' }) as HTMLButtonElement).disabled).toBe(false),
    );
    expect(screen.queryByRole('alert')).toBeNull();
    expect(toastErrorSpy).not.toHaveBeenCalled();
    expect(toastSuccessSpy).not.toHaveBeenCalled();
    expect(recordings.selectedRecording?.soap_note).toBe('Prior saved SOAP note');
  });

  it('#87.6: handleCancel IPC rejection shows an error toast without clearing active generating state', async () => {
    let resolveGenerate!: (val: unknown) => void;
    const toastErrorSpy = vi.spyOn(toasts, 'error');

    saved = fixture('rec-cancel-err');
    recordings.selectedRecording = saved;

    vi.mocked(invoke).mockImplementation(async (command) => {
      if (command === 'generate_soap') {
        return new Promise((res) => (resolveGenerate = res));
      }
      if (command === 'cancel_generation') {
        throw new Error('Cancel IPC failed');
      }
      if (command === 'get_recording') return saved;
      if (command === 'get_generation_freshness') {
        return {
          soap: { status: 'unknown', reasons: [] },
          referral: { status: 'unknown', reasons: [] },
          letter: { status: 'unknown', reasons: [] },
          peer_discussion: { status: 'unknown', reasons: [] },
        };
      }
      return [];
    });

    render(GenerateTab);
    await fireEvent.click(screen.getByRole('button', { name: 'Generate SOAP note' }));
    const cancelBtn = await screen.findByRole('button', { name: 'Cancel SOAP note generation' });

    await fireEvent.click(cancelBtn);
    await waitFor(() =>
      expect(toastErrorSpy).toHaveBeenCalledWith('Failed to cancel generation: unexpected error'),
    );

    // Generation is STILL running on the backend — store must keep `generating` active
    // and must NOT show a generation-failed error banner.
    expect(generation.state.generating).toBe('soap');
    expect(generation.state.generatingRecordingId).toBe('rec-cancel-err');
    expect(generation.state.cancelling).toBe(false);
    expect(generation.state.error).toBeNull();

    // Cleanly finish the in-flight run so no promise leaks.
    resolveGenerate({ outcome: 'applied', text: 'Done SOAP' });
    await waitFor(() => expect(generation.state.generating).toBeNull());
  });

  it('#87.6: superseded generation completing late cannot wipe a subsequent recording live generation state', async () => {
    let rejectRun1!: (err: unknown) => void;
    let resolveRun2!: (val: unknown) => void;
    const recA = fixture('rec-race-a');
    const recB = fixture('rec-race-b');
    recordings.selectedRecording = recA;

    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === 'generate_soap') {
        const rid = (args as { recordingId: string }).recordingId;
        if (rid === 'rec-race-a') {
          return new Promise((_res, rej) => (rejectRun1 = rej));
        }
        return new Promise((res) => (resolveRun2 = res));
      }
      if (command === 'get_recording') return recordings.selectedRecording;
      if (command === 'get_generation_freshness') {
        return {
          soap: { status: 'unknown', reasons: [] },
          referral: { status: 'unknown', reasons: [] },
          letter: { status: 'unknown', reasons: [] },
          peer_discussion: { status: 'unknown', reasons: [] },
        };
      }
      return [];
    });

    render(GenerateTab);
    await fireEvent.click(screen.getByRole('button', { name: 'Generate SOAP note' }));
    await waitFor(() => expect(generation.state.generatingRecordingId).toBe('rec-race-a'));

    // Switch to Rec B and start Run #2 (e.g. if a new run supersedes Run #1).
    recordings.selectedRecording = recB;
    const run2Id = generation.startGenerating('letter', 'rec-race-b');
    expect(generation.state.generating).toBe('letter');

    // Run #1 rejects late — must NOT wipe Run #2's active generating state or set error.
    rejectRun1(new Error('Late Rec A timeout'));
    await new Promise((r) => setTimeout(r, 20));
    expect(generation.state.generating).toBe('letter');
    expect(generation.state.generatingRecordingId).toBe('rec-race-b');
    expect(generation.state.error).toBeNull();

    generation.finish(run2Id);
    void resolveRun2;
  });

  it('#11-8: transient selectRecording refresh failure after applied generation surfaces a sanitized error toast instead of swallowing', async () => {
    const errSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    const toastErrorSpy = vi.spyOn(toasts, 'error');
    const toastSuccessSpy = vi.spyOn(toasts, 'success');
    vi.mocked(invoke).mockImplementation(async (command) => {
      if (command === 'generate_soap') {
        return { outcome: 'applied', text: 'Fresh SOAP' };
      }
      if (command === 'get_recording') {
        throw new Error('Content changed during read for Jane_Doe.wav');
      }
      if (command === 'get_generation_freshness') {
        return {
          soap: { status: 'unknown', reasons: [] },
          referral: { status: 'unknown', reasons: [] },
          letter: { status: 'unknown', reasons: [] },
          peer_discussion: { status: 'unknown', reasons: [] },
        };
      }
      return [];
    });

    try {
      render(GenerateTab);
      await fireEvent.click(screen.getByRole('button', { name: 'Generate SOAP note' }));
      await waitFor(() =>
        expect(toastErrorSpy).toHaveBeenCalledWith(
          expect.stringContaining('failed to refresh view: unexpected error'),
        ),
      );
      expect(toastErrorSpy.mock.calls[0]?.[0]).not.toContain('Jane_Doe');
      expect(toastSuccessSpy).not.toHaveBeenCalled();
      expect(generation.state.generating).toBeNull();
    } finally {
      errSpy.mockRestore();
    }
  });

  it('#11-16: disables generation and shows status notice while a pipeline is active for the selected recording', async () => {
    const { pipeline } = await import('../stores/pipeline.svelte');
    pipeline.state = {
      current: {
        recordingId: 'synthetic-a',
        stage: 'transcribing',
        transcriptionStage: 'transcribing',
        error: null,
        warning: null,
        progress: null,
        startedAt: Date.now(),
        finishedAt: null,
      },
      active: {
        'synthetic-a': {
          recordingId: 'synthetic-a',
          stage: 'transcribing',
          transcriptionStage: 'transcribing',
          error: null,
          warning: null,
          progress: null,
          startedAt: Date.now(),
          finishedAt: null,
        },
      },
    };
    try {
      render(GenerateTab);
      expect(screen.getByText(/Transcription pipeline is still running/i)).toBeTruthy();
      expect((screen.getByRole('button', { name: 'Generate SOAP note' }) as HTMLButtonElement).disabled).toBe(true);
    } finally {
      pipeline.reset();
    }
  });
});
