// @vitest-environment jsdom
import { render, screen, cleanup, waitFor } from '@testing-library/svelte';
import { fireEvent } from '@testing-library/dom';
import { tick } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { CONTENT_FIELDS } from '../api/editOperations';
import { editLedger } from './editLedger.svelte';
import { editParticipant } from './editParticipant';
import { editorFrontier } from './editorFrontier';
import { recordings } from './recordings.svelte';
import EditorTab from '../pages/EditorTab.svelte';
import type { Recording } from '../types';
import { copyToClipboard } from '../utils/clipboard';
import { COPY_CAVEAT } from '../utils/copyLogic';
vi.mock('../utils/clipboard', () => ({ copyToClipboard: vi.fn().mockResolvedValue(undefined) }));
import { deferred, syntheticTransport, readySyntheticEditor, RECORDING_ID, OTHER_ID, INCARNATION } from '../testFixtures/editTransport';
vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn() }));
vi.mock('@tauri-apps/plugin-dialog', () => ({ save: vi.fn() }));
vi.mock('../stores/settings.svelte', () => ({ settings: { state: { icd_version: '9', sync_content: false } } }));
vi.mock('../stores/icd9.svelte', () => ({ icd9: { codeSet: [], descriptions: {}, loadError: null } }));
vi.mock('../stores/rsvp.svelte', () => ({ rsvp: { openSoap: vi.fn(), openGeneric: vi.fn() } }));
vi.mock('../stores/toasts.svelte', () => ({ toasts: { error: vi.fn(), success: vi.fn(), add: vi.fn() } }));
vi.mock('../components/rich_editor/spellcheck/spellchecker', () => ({ getSpellchecker: () => ({ load: async () => {}, check: () => true, checkWord: () => true }) }));
const inv = vi.mocked(invoke);
const lis = vi.mocked(listen);
function rec(id = RECORDING_ID): Recording {
  return { id, filename: 'synthetic.wav', transcript: 'Synthetic original.', soap_note: 'Synthetic note.', referral: null, letter: null, peer_discussion: null, chat: null,
    patient_name: null, metadata: { diarization_outcome: 'off' }, status: { status: 'completed', completed_at: '2026-01-01T00:00:00Z' },
    created_at: '2026-01-01T00:00:00Z', tags: [], audio_path: 'synthetic-not-opened.wav', duration_seconds: null, file_size_bytes: null, stt_provider: null, ai_provider: null } as Recording;
}
async function typeTranscript(text: string) {
  await fireEvent.click(screen.getByText('Edit'));
  const textarea = document.querySelector('textarea')!;
  fireEvent.input(textarea, { target: { value: text } });
  return textarea;
}
let transport: ReturnType<typeof syntheticTransport>;
beforeEach(async () => {
  vi.clearAllMocks();
  transport = await readySyntheticEditor(inv, lis);
  recordings.selectedRecording = rec();
  transport.record = rec();
});
afterEach(() => {
  cleanup();
  editParticipant.stop();
  editorFrontier.resetForTests();
  editLedger.resetForTests();
  recordings.selectedRecording = null;
});

describe('Stage16 App participant and actual editor integration', () => {
  it.each(['Reviewer accepted pre-Done.', ''])('retains acknowledged pre-Done Retry text %j through remount, Copy and Done without a stale edit', async (accepted) => {
    // Copy is authorized by persisted synthetic metadata, never by typed text.
    recordings.selectedRecording = { ...rec(), metadata: { transcript_format_version: 2 } };
    const view = render(EditorTab, { tabId: 'transcript' });
    await typeTranscript(accepted);
    const target = editorFrontier.target(RECORDING_ID, 'transcript')!;
    expect(editLedger.getLatest(target)).toBe(accepted);
    expect(recordings.selectedRecording.transcript).toBe('Synthetic original.');
    await fireEvent.click(screen.getByText('Retry save'));
    await waitFor(() => expect(editLedger.isSaved(target)).toBe(true));
    const receipt = editLedger.savedReceipt(target)!;
    expect(receipt).toMatchObject({ recordingId: RECORDING_ID, incarnation: INCARNATION, field: 'transcript', resultGeneration: '2' });
    view.unmount();
    render(EditorTab, { tabId: 'transcript' });
    await fireEvent.click(screen.getByText('Edit'));
    // Original independent review's actual UI assertion, before any reread.
    expect((document.querySelector('textarea') as HTMLTextAreaElement).value).toBe(accepted);
    expect(editorFrontier.token(target)).toBe(1);
    if (accepted) {
      await fireEvent.click(screen.getByText('Copy'));
      expect(copyToClipboard).toHaveBeenLastCalledWith(COPY_CAVEAT + accepted);
    } else {
      expect(screen.queryByText('Copy')).toBeNull(); // unchanged empty-copy policy
    }
    await fireEvent.click(screen.getByText('Done'));
    // Wait past the 1s debounce: because the pre-Done Retry already acknowledged
    // this exact frontier token, Done must NOT issue a redundant duplicate write (#11-3).
    await new Promise((r) => setTimeout(r, 1150));
    expect(transport.operations.size).toBe(1);
    expect(editLedger.isSaved(target)).toBe(true);
    expect([...transport.operations.values()].map((op) => [op.value, op.expectedGeneration])).toEqual([[accepted, '1']]);
    expect(recordings.selectedRecording?.transcript).toBe(accepted);
    expect(editorFrontier.token(target)).toBe(1); // Done did not admit stale selected text
  });
  it('keeps exact acknowledged text across identity-only remount reads but yields to later identity-qualified remote content', async () => {
    recordings.selectedRecording = { ...rec(), metadata: { transcript_format_version: 2 } };
    const view = render(EditorTab, { tabId: 'transcript' });
    await typeTranscript('Acknowledged local.');
    const target = editorFrontier.target(RECORDING_ID, 'transcript')!;
    await fireEvent.click(screen.getByText('Retry save'));
    await waitFor(() => expect(editLedger.isSaved(target)).toBe(true));
    expect(editorFrontier.value(target, 'Synthetic original.')).toBe('Acknowledged local.');
    await editorFrontier.prepare(RECORDING_ID, () => true);
    expect(editorFrontier.identity(RECORDING_ID)?.generations.transcript).toBe('2');
    expect(editorFrontier.value(target, 'Synthetic original.')).toBe('Acknowledged local.');
    // Real shared read path sandwiches content in two matching identities.
    transport.generations.transcript = '3';
    transport.record = { ...rec(), transcript: 'Later remote.', metadata: { transcript_format_version: 2 } };
    await recordings.select(RECORDING_ID);
    await tick();
    expect(editorFrontier.identity(RECORDING_ID)?.generations.transcript).toBe('3');
    expect(recordings.selectedRecording?.transcript).toBe('Later remote.');
    expect(editorFrontier.value(target, 'Later remote.')).toBe('Later remote.');
    expect(screen.queryByText('Saved')).toBeNull();
    view.unmount();
    render(EditorTab, { tabId: 'transcript' });
    await fireEvent.click(screen.getByText('Edit'));
    expect((document.querySelector('textarea') as HTMLTextAreaElement).value).toBe('Later remote.');
    await fireEvent.click(screen.getByText('Copy'));
    expect(copyToClipboard).toHaveBeenLastCalledWith(COPY_CAVEAT + 'Later remote.');
    await fireEvent.click(screen.getByText('Done'));
    await waitFor(() => expect(transport.operations.size).toBe(2), { timeout: 3000 });
    await waitFor(() => expect(editLedger.isSaved(target)).toBe(true));
    expect([...transport.operations.values()].at(-1)).toMatchObject({ value: 'Later remote.', expectedGeneration: '3' });
  });
  it('late Retry acknowledgment A cannot project over newer accepted B, even with ABA text and remount', async () => {
    const ack = deferred(); transport.ackGate = ack.promise;
    recordings.selectedRecording = { ...rec(), metadata: { transcript_format_version: 2 } };
    const view = render(EditorTab, { tabId: 'transcript' });
    const textarea = await typeTranscript('A.');
    const target = editorFrontier.target(RECORDING_ID, 'transcript')!;
    await fireEvent.click(screen.getByText('Retry save'));
    await waitFor(() => expect(editLedger.opStates(target)).toContain('applied'));
    fireEvent.input(textarea, { target: { value: 'B.' } });
    fireEvent.input(textarea, { target: { value: 'A.' } }); // equal bytes, distinct frontier
    const token = editorFrontier.token(target);
    ack.resolve();
    await waitFor(() => expect(editLedger.opStates(target)).toContain('acknowledged'));
    expect(editLedger.savedReceipt(target)).toBeNull();
    expect(editLedger.isSaved(target)).toBe(false);
    expect(editorFrontier.token(target)).toBe(token);
    expect(screen.queryByText('Saved')).toBeNull();
    fireEvent.input(textarea, { target: { value: 'Newest B.' } });
    view.unmount(); render(EditorTab, { tabId: 'transcript' });
    await fireEvent.click(screen.getByText('Edit'));
    expect((document.querySelector('textarea') as HTMLTextAreaElement).value).toBe('Newest B.');
    await fireEvent.click(screen.getByText('Copy'));
    expect(copyToClipboard).toHaveBeenLastCalledWith(COPY_CAVEAT + 'Newest B.');
    transport.ackGate = null;
    await fireEvent.click(screen.getByText('Retry save'));
    await waitFor(() => expect(editLedger.isSaved(target)).toBe(true));
    expect([...transport.operations.values()].map((op) => [op.value, op.expectedGeneration])).toEqual([['A.', '1'], ['Newest B.', '2']]);
    expect((document.querySelector('textarea') as HTMLTextAreaElement).value).toBe('Newest B.');
  });
  it('acknowledged projection is exact to recording, incarnation and field, never old receipts on replacement', async () => {
    const target = editorFrontier.target(RECORDING_ID, 'transcript')!;
    editorFrontier.admit(target, 'Only original transcript.');
    await editorFrontier.save(target, 'Only original transcript.');
    expect(editorFrontier.value(editorFrontier.target(RECORDING_ID, 'soap_note')!, 'Other field.')).toBe('Other field.');
    editorFrontier.adoptIdentity(transport.identity(OTHER_ID));
    expect(editorFrontier.value(editorFrontier.target(OTHER_ID, 'transcript')!, 'Other recording.')).toBe('Other recording.');
    transport.incarnation = '66666666-6666-4666-8666-666666666666';
    editorFrontier.adoptIdentity(transport.identity());
    const replacement = editorFrontier.target(RECORDING_ID, 'transcript')!;
    expect(replacement.incarnation).not.toBe(target.incarnation);
    expect(editorFrontier.value(replacement, 'Replacement content.')).toBe('Replacement content.');
    expect(editLedger.savedReceipt(replacement)).toBeNull();
  });
  it('installs BOTH listeners before backend readiness and prevents input before session+identity+listener readiness', async () => {
    transport = syntheticTransport(inv, lis);
    inv.mockClear();
    const gate = deferred(); transport.listenerGate = gate.promise;
    const starting = editParticipant.start();
    render(EditorTab, { tabId: 'transcript' });
    expect((screen.getByText('Edit') as HTMLButtonElement).disabled).toBe(true);
    expect(inv.mock.calls.some(([c]) => c === 'ready_edit_frontier')).toBe(false);
    gate.resolve(); await starting;
    await waitFor(() => expect((screen.getByText('Edit') as HTMLButtonElement).disabled).toBe(false));
    expect(transport.events.has('edit-frontier-freeze')).toBe(true);
    expect(transport.events.has('edit-frontier-resume')).toBe(true);
  });
  it('admits transcript synchronously BEFORE Done, rejects late text without display, exact backend resume only, retains draft across remount', async () => {
    const view = render(EditorTab, { tabId: 'transcript' });
    const textarea = await typeTranscript('Accepted before Done.');
    const target = editorFrontier.target(RECORDING_ID, 'transcript')!;
    expect(editLedger.getLatest(target)).toBe('Accepted before Done.');
    const before = editorFrontier.capture(RECORDING_ID);
    transport.events.get('edit-frontier-freeze')!({ payload: { attempt: 'attempt-A' } });
    expect(editLedger.isFrozen()).toBe(true); // before any await/render
    fireEvent.input(textarea, { target: { value: 'REFUSED text' } });
    expect(textarea.value).toBe('Accepted before Done.');
    expect(editorFrontier.matches(before)).toBe(true);
    await tick();
    expect((screen.getByText('Done') as HTMLButtonElement).disabled).toBe(true);
    await waitFor(() => expect(screen.getAllByText(/Close refused/).length).toBeGreaterThan(0));
    expect(inv.mock.calls.some(([c]) => c === 'acknowledge_edit_frontier')).toBe(false);
    transport.events.get('edit-frontier-resume')!({ payload: { attempt: 'foreign' } });
    expect(editLedger.isFrozen()).toBe(true);
    transport.events.get('edit-frontier-resume')!({ payload: { attempt: 'attempt-A' } });
    expect(editLedger.isFrozen()).toBe(false);
    view.unmount();
    recordings.selectedRecording = rec(OTHER_ID);
    editorFrontier.adoptIdentity(transport.identity(OTHER_ID));
    render(EditorTab, { tabId: 'transcript' });
    expect(screen.queryByText('Accepted before Done.')).toBeNull();
    cleanup(); recordings.selectedRecording = rec();
    render(EditorTab, { tabId: 'transcript' });
    await fireEvent.click(screen.getByText('Edit'));
    const again = document.querySelector('textarea')!;
    expect(again.value).toBe('Accepted before Done.');
    fireEvent.input(again, { target: { value: 'Still accepted.' } });
    expect(again.value).toBe('Still accepted.');
    expect(editLedger.getLatest(target)).toBe('Still accepted.');
  });
  it('requires exact ack for Saved, retains newer B on late A ack, and normal sequential edits use new immutable operations', async () => {
    const ack = deferred(); transport.ackGate = ack.promise;
    render(EditorTab, { tabId: 'transcript' });
    const textarea = await typeTranscript('Value A.');
    const target = editorFrontier.target(RECORDING_ID, 'transcript')!;
    const saving = editorFrontier.save(target, 'Value A.');
    await waitFor(() => expect(editLedger.opStates(target)).toContain('applied'));
    expect(screen.queryByText('Saved')).toBeNull();
    fireEvent.input(textarea, { target: { value: 'Value B.' } });
    ack.resolve(); await saving; await tick();
    expect(editLedger.getLatest(target)).toBe('Value B.');
    expect(screen.queryByText('Saved')).toBeNull();
    transport.ackGate = null;
    await fireEvent.click(screen.getByText('Done'));
    await editorFrontier.save(target, 'Value B.');
    await waitFor(() => expect(screen.getByText('Saved')).toBeTruthy());
    expect(editLedger.isSaved(target)).toBe(true);
    const ops = [...transport.operations.values()];
    expect(ops.map((o) => [o.value, o.expectedGeneration])).toEqual([['Value A.', '1'], ['Value B.', '2']]);
    expect(ops[0].operationId).not.toBe(ops[1].operationId);
    expect(Object.isFrozen(ops[0])).toBe(true);
    transport.events.get('edit-frontier-freeze')!({ payload: { attempt: 'clean' } });
    await waitFor(() => expect(inv.mock.calls.filter(([c]) => c === 'acknowledge_edit_frontier').map(([, a]) => a)).toEqual([{ attempt: 'clean' }]));
    expect(editLedger.isFrozen()).toBe(true);
  });
  it('registration failure is visible and retained across unmount; Retry is a new operation and can finish the positive save/close flow', async () => {
    transport.failRegister = true;
    render(EditorTab, { tabId: 'transcript' });
    await typeTranscript('Retained registration failure.');
    await fireEvent.click(screen.getByText('Done'));
    const target = editorFrontier.target(RECORDING_ID, 'transcript')!;
    await editorFrontier.save(target, 'Retained registration failure.');
    const first = editLedger.currentOperationId(target)!;
    expect(editLedger.opState(target, first)).toBe('registration-failed');
    cleanup(); render(EditorTab, { tabId: 'transcript' });
    expect(screen.getByText(/Unsaved edits retained/)).toBeTruthy();
    expect(screen.queryByText('Saved')).toBeNull();
    transport.failRegister = false;
    await fireEvent.click(screen.getByText('Retry save'));
    await waitFor(() => expect(editLedger.isSaved(target)).toBe(true));
    expect(editLedger.currentOperationId(target)).not.toBe(first);
    transport.events.get('edit-frontier-freeze')!({ payload: { attempt: 'retry-close' } });
    await waitFor(() => expect(inv.mock.calls.some(([c]) => c === 'acknowledge_edit_frontier')).toBe(true));
  });
  it('explicit coherent conflict refresh retains text and creates NEW operation, never rebases the failed envelope', async () => {
    const target = editorFrontier.target(RECORDING_ID, 'soap_note')!;
    editorFrontier.admit(target, 'Local note.'); transport.conflict = true; transport.generations.soap_note = '7';
    await editorFrontier.save(target, 'Local note.');
    const first = editLedger.currentOperationId(target)!;
    expect(editLedger.opState(target, first)).toBe('conflict');
    expect(await editorFrontier.refresh(target, () => true)).toBe(true);
    expect(editLedger.getLatest(target)).toBe('Local note.');
    transport.conflict = false; await editorFrontier.retry(target);
    expect(editLedger.envelopeOf(target, first)?.expectedGeneration).toBe('1');
    expect(editLedger.envelopeOf(target, editLedger.currentOperationId(target)!)?.expectedGeneration).toBe('7');
    expect(editLedger.isSaved(target)).toBe(true);
  });
  it('checks dirty token and incarnation at DELIVERY of identity refresh and never adopts stale producer/read responses', async () => {
    const target = editorFrontier.target(RECORDING_ID, 'transcript')!;
    const gate = deferred(); transport.readGate = gate.promise;
    const refresh = editorFrontier.refresh(target, () => true);
    editorFrontier.admit(target, 'Typed while read awaited.');
    gate.resolve(); expect(await refresh).toBe(false);
    transport.readGate = null;
    const contentGate = deferred<Recording>();
    inv.mockImplementationOnce(async () => transport.identity()).mockImplementationOnce(() => contentGate.promise);
    const reading = recordings.select(RECORDING_ID);
    await tick();
    editorFrontier.admit(target, 'Newest accepted text.');
    contentGate.resolve(rec()); await reading;
    expect(editLedger.getLatest(target)).toBe('Newest accepted text.');
    expect(recordings.selectedRecording?.transcript).toBe('Synthetic original.');
    transport.incarnation = '66666666-6666-4666-8666-666666666666';
    await expect(editorFrontier.prepare(RECORDING_ID, () => true)).rejects.toThrow('incarnation changed');
    expect(editorFrontier.identity(RECORDING_ID)?.incarnation).toBe(INCARNATION);
  });
  it('uses the real rich-editor transaction callback on ALL document editors and restores refused text synchronously', async () => {
    for (const tabId of ['soap', 'referral', 'letter', 'peer_discussion'] as const) {
      recordings.selectedRecording = { ...rec(), referral: 'Synthetic referral.', letter: 'Synthetic letter.', peer_discussion: 'Synthetic peer.' };
      render(EditorTab, { tabId });
      await tick();
      const element = document.querySelector('.ProseMirror') as HTMLElement & { editor: import('@tiptap/core').Editor };
      expect(element).toBeTruthy();
      const editor = element.editor;
      editor.commands.setContent(`Accepted ${tabId}.`, { emitUpdate: true });
      const field = tabId === 'soap' ? 'soap_note' : tabId;
      const target = editorFrontier.target(RECORDING_ID, field)!;
      expect(editLedger.getLatest(target)).toBe(`Accepted ${tabId}.`);
      editLedger.freeze('rich-freeze');
      editor.commands.setContent('REFUSED rich text', { emitUpdate: true });
      expect(element.textContent).not.toContain('REFUSED');
      expect(editLedger.getLatest(target)).toBe(`Accepted ${tabId}.`);
      editLedger.resume('rich-freeze');
      cleanup();
    }
  });
  it('late save acknowledgment remains on A and never projects Saved or text into selected B', async () => {
    const target = editorFrontier.target(RECORDING_ID, 'transcript')!;
    editorFrontier.admit(target, 'Accepted A.');
    const gate = deferred(); transport.ackGate = gate.promise;
    const pending = editorFrontier.save(target, 'Accepted A.');
    await waitFor(() => expect(editLedger.opStates(target)).toContain('applied'));
    recordings.selectedRecording = rec(OTHER_ID);
    editorFrontier.adoptIdentity(transport.identity(OTHER_ID));
    render(EditorTab, { tabId: 'transcript' });
    gate.resolve(); await pending; await tick();
    expect(recordings.selectedRecording.id).toBe(OTHER_ID);
    expect(screen.queryByText('Saved')).toBeNull();
    expect(screen.queryByText('Accepted A.')).toBeNull();
    expect(editLedger.isSaved(target)).toBe(true);
  });
  it('unmount during listener installation cleans late listeners and cannot advertise readiness', async () => {
    transport = syntheticTransport(inv, lis); inv.mockClear();
    const gate = deferred(); transport.listenerGate = gate.promise;
    const pending = editParticipant.start();
    editParticipant.stop();
    gate.resolve(); await pending;
    expect(transport.events.size).toBe(0);
    expect(editParticipant.isReady()).toBe(false);
    expect(inv.mock.calls.some(([c]) => c === 'ready_edit_frontier')).toBe(false);
  });
  it('every target retains independent admission/dirty tokens and old selection delivery cannot change another recording', async () => {
    for (const field of CONTENT_FIELDS) {
      const t = editorFrontier.target(RECORDING_ID, field)!;
      expect(editorFrontier.admit(t, `synthetic-${field}`)).toBe(true);
      expect(editLedger.getLatest(t)).toBe(`synthetic-${field}`);
    }
    const gate = deferred(); transport.readGate = gate.promise;
    const pending = recordings.select(RECORDING_ID);
    recordings.selectedRecording = rec(OTHER_ID);
    gate.resolve(); await pending;
    expect(recordings.selectedRecording?.id).toBe(OTHER_ID);
    expect(editorFrontier.hasDraft(RECORDING_ID)).toBe(true);
  });

  it('#11-3: hides Retry save during a healthy 1s debounce in RichEditor', async () => {
    render(EditorTab, { tabId: 'soap' });
    await tick();
    const element = document.querySelector('.ProseMirror') as HTMLElement & { editor: import('@tiptap/core').Editor };
    expect(element).toBeTruthy();
    element.editor.commands.setContent('Typing during healthy debounce.', { emitUpdate: true });
    await tick();

    expect(screen.getByText('Unsaved changes')).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Retry save' })).toBeNull();
  });

  it('#11-7: resets copy-blocked state and save/identity errors when switching selected recordings', async () => {
    // Recording A lacks copy-safe metadata -> triggers copy-blocked state.
    recordings.selectedRecording = { ...rec(RECORDING_ID), metadata: { diarization_outcome: 'completed' } };
    editorFrontier.adoptIdentity(transport.identity(OTHER_ID));
    render(EditorTab, { tabId: 'transcript' });

    await fireEvent.click(screen.getByRole('button', { name: 'Copy' }));
    await waitFor(() => expect(screen.getByTestId('copy-block-message')).toBeTruthy());

    // Switch to Recording B -> copy-blocked banner must clear immediately.
    recordings.selectedRecording = { ...rec(OTHER_ID), metadata: { transcript_format_version: 2 } };
    await tick();
    expect(screen.queryByTestId('copy-block-message')).toBeNull();
    expect((screen.getByRole('button', { name: 'Copy' }) as HTMLButtonElement).disabled).toBe(false);
  });

  it('#11-10: publicationSealed(target) makes EditorTab readonly until released', async () => {
    render(EditorTab, { tabId: 'transcript' });
    const target = editorFrontier.target(RECORDING_ID, 'transcript')!;
    expect((screen.getByText('Edit') as HTMLButtonElement).disabled).toBe(false);

    editLedger.sealPublication('seal-ui-1', [target]);
    await tick();
    expect((screen.getByText('Edit') as HTMLButtonElement).disabled).toBe(true);

    editLedger.releasePublication('seal-ui-1');
    await tick();
    expect((screen.getByText('Edit') as HTMLButtonElement).disabled).toBe(false);
  });
});
