// @vitest-environment jsdom
import { beforeEach, afterEach, expect, it, vi } from 'vitest';
import { render, screen, fireEvent, cleanup } from '@testing-library/svelte';
import { writable, fromStore } from 'svelte/store';
import { tick } from 'svelte';
const selection = writable({ id: 'rec-1', soap_note: 'A clinician' });
const selected = fromStore(selection);
const ident = writable({ recordingId: 'rec-1', incarnation: 'inc-1', generations: { soap_note: '3' } });
const identity = fromStore(ident);
const h = vi.hoisted(() => ({ detail: vi.fn(), apply: vi.fn(), error: vi.fn() }));
vi.mock('../stores/recordings.svelte', () => ({ recordings: { get selectedRecording() { return selected.current; } }, selectRecording: vi.fn() }));
vi.mock('../stores/editorFrontier', () => ({ editorFrontier: {
  subscribe: (f: any) => ident.subscribe(f), identity: () => identity.current,
  capture: () => ({ incarnation: identity.current.incarnation, gen: identity.current.generations.soap_note }),
  matches: (s: any) => s.incarnation === identity.current.incarnation && s.gen === identity.current.generations.soap_note,
  value: (_t: any, v: string) => v,
} }));
vi.mock('../stores/editLedger.svelte', () => ({ editLedger: { needsAttention: () => false, savedReceipt: () => null } }));
vi.mock('../api/generatedDrafts', () => ({ listGeneratedDrafts: vi.fn(async () => [draft(), draft('rec-2')]), getGeneratedDraft: (...a: any[]) => h.detail(...a), applyGeneratedDraft: (...a: any[]) => h.apply(...a), dismissGeneratedDraft: vi.fn(), retryPreserveGeneratedDraft: vi.fn() }));
vi.mock('../stores/toasts.svelte', () => ({ toasts: { success: vi.fn(), error: (...a: any[]) => h.error(...a) } }));
vi.mock('../api/logging', () => ({ log: { warn: vi.fn() } }));
import { generatedDrafts } from '../stores/generatedDrafts.svelte';
import GeneratedDraftsBanner from './GeneratedDraftsBanner.svelte';
const draft = (recordingId = 'rec-1') => ({ draftId: recordingId, jobId: recordingId, recordingId, field: 'soap_note', source: 'db', lifecycleState: 'unapplied', bodyPreview: 'truncated', observedTargetGeneration: '4' }) as any;
beforeEach(() => {
  vi.clearAllMocks(); generatedDrafts.resetForTests();
  selection.set({ id: 'rec-1', soap_note: 'A clinician' });
  ident.set({ recordingId: 'rec-1', incarnation: 'inc-1', generations: { soap_note: '3' } });
  generatedDrafts.state = { drafts: [draft(), draft('rec-2')], recordingId: 'rec-1', loading: false };
  h.detail.mockResolvedValue({ ...draft(), incarnation: 'inc-1', body: 'A FULL generated' });
});
afterEach(cleanup);
it('R6 already-open preview closes on A to B selection even when B has drafts', async () => {
  render(GeneratedDraftsBanner);
  await fireEvent.click(screen.getByRole('button', { name: 'Preview kept SOAP note draft' }));
  expect(screen.getByRole('dialog')).toBeTruthy();
  selection.set({ id: 'rec-2', soap_note: 'B clinician' }); await tick();
  expect(screen.queryByRole('dialog')).toBeNull();
});
it('R6 already-open preview closes on same-record incarnation replacement', async () => {
  render(GeneratedDraftsBanner);
  await fireEvent.click(screen.getByRole('button', { name: 'Preview kept SOAP note draft' }));
  expect(screen.getByRole('dialog')).toBeTruthy();
  ident.set({ recordingId: 'rec-1', incarnation: 'replacement', generations: { soap_note: '0' } }); await tick();
  expect(screen.queryByRole('dialog')).toBeNull();
});
it('R6 Apply is disabled before Preview; conflict closes it and requires explicit reinspection', async () => {
  render(GeneratedDraftsBanner);
  expect((screen.getByRole('button', { name: 'Apply kept SOAP note draft' }) as HTMLButtonElement).disabled).toBe(true);
  await fireEvent.click(screen.getByRole('button', { name: 'Preview kept SOAP note draft' }));
  h.apply.mockResolvedValue({ status: 'conflict', currentGeneration: '5' });
  await fireEvent.click(screen.getByRole('button', { name: 'Apply kept SOAP note draft' }));
  await vi.waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
  expect((screen.getByRole('button', { name: 'Apply kept SOAP note draft' }) as HTMLButtonElement).disabled).toBe(true);
});
it('R6 late detail is fenced by incarnation, errors remain visible and never use bodyPreview', async () => {
  let done!: (v: any) => void; h.detail.mockImplementationOnce(() => new Promise(r => done = r));
  render(GeneratedDraftsBanner);
  await fireEvent.click(screen.getByRole('button', { name: 'Preview kept SOAP note draft' }));
  ident.set({ recordingId: 'rec-1', incarnation: 'replacement', generations: { soap_note: '0' } }); await tick();
  done({ ...draft(), incarnation: 'inc-1', body: 'late A' }); await tick(); await tick();
  expect(screen.queryByRole('dialog')).toBeNull();
  h.detail.mockResolvedValueOnce(null);
  await fireEvent.click(screen.getByRole('button', { name: 'Preview kept SOAP note draft' }));
  expect(screen.getByTestId('draft-preview-error').textContent).toContain('full draft');
  expect(screen.queryByLabelText('Generated draft text')).toBeNull();
});
