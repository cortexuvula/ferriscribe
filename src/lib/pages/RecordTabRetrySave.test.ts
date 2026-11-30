// @vitest-environment jsdom
import { beforeEach, afterEach, expect, it, vi } from 'vitest';
import { render, screen, fireEvent, cleanup } from '@testing-library/svelte';
const h = vi.hoisted(() => ({ list: vi.fn(), retry: vi.fn(), inference: vi.fn(), error: vi.fn(), success: vi.fn() }));
vi.mock('../api/generatedDrafts', () => ({
 listGeneratedDrafts: (...a: any[]) => h.list(...a), retryPreserveGeneratedDraft: (...a: any[]) => h.retry(...a),
 getGeneratedDraft: vi.fn(), applyGeneratedDraft: vi.fn(), dismissGeneratedDraft: vi.fn(),
}));
vi.mock('../stores/recordings.svelte', () => ({ recordings: { selectedRecording: { id: 'OTHER', metadata: null }, load: vi.fn() }, selectRecording: vi.fn() }));
vi.mock('../stores/pipeline.svelte', () => ({ pipeline: {
 state: { current: { recordingId: 'PIPELINE', stage: 'preservation_failed', error: 'full output retained', startedAt: 0, finishedAt: 1 }, active: {} },
 retry: (...a: any[]) => h.inference(...a), launch: vi.fn(), cancel: vi.fn(),
} }));
vi.mock('../api/generation', () => ({ generateSoap: (...a: any[]) => h.inference(...a) }));
vi.mock('../stores/toasts.svelte', () => ({ toasts: { error: (...a: any[]) => h.error(...a), success: (...a: any[]) => h.success(...a) } }));
vi.mock('../stores/audio.svelte', () => ({ audio: { state: { state: 'stopped', lastRecordingId: 'PIPELINE' }, busy: false } }));
vi.mock('../stores/settings.svelte', () => ({ settings: { state: { icd_version: 'icd9', patient_context_collapsed: false, soap_notification_sound: false } } }));
vi.mock('../stores/contextTemplates.svelte', () => ({ contextTemplates: { state: { templates: [] }, templates: [], load: vi.fn() } }));
vi.mock('../stores/recordSidebar.svelte', () => ({ recordSidebar: { open: false, width: 360 } }));
vi.mock('../composables/useOcr.svelte', () => ({ useOcr: () => ({ state: {}, clearOcr: vi.fn(), isBusy: false, ocrTextDisplay: '' }) }));
vi.mock('../api/backup', () => ({ getBackupStatus: vi.fn(async () => ({})), isProtected: () => true }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn(async () => null) }));
vi.mock('@tauri-apps/plugin-dialog', () => ({ open: vi.fn() }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock('../components/RecordingHeader.svelte', async () => ({ default: (await import('../../test/EmptyPeripheral.svelte')).default }));
vi.mock('./record/RecordingStateCards.svelte', async () => ({ default: (await import('../../test/ProcessRecordingPeripheral.svelte')).default }));
vi.mock('./record/PatientContextSidebar.svelte', async () => ({ default: (await import('../../test/EmptyPeripheral.svelte')).default }));
vi.mock('./record/ResizeHandle.svelte', async () => ({ default: (await import('../../test/EmptyPeripheral.svelte')).default }));
import RecordTab from './RecordTab.svelte';
import { generatedDrafts } from '../stores/generatedDrafts.svelte';
beforeEach(() => { vi.clearAllMocks(); generatedDrafts.resetForTests(); });
afterEach(cleanup);
it('R6 real PipelineStatus -> RecordTab -> store saves an unselected pipeline recording with ZERO inference calls', async () => {
 h.list.mockResolvedValue([{ recordingId: 'PIPELINE', jobId: 'HELD', draftId: '', lifecycleState: 'preservation_failed', source: 'retry_memory' }]);
 h.retry.mockResolvedValue({ draftId: 'SAVED', jobId: 'HELD', recordingId: 'PIPELINE' });
 render(RecordTab);
 await fireEvent.click(screen.getByRole('button', { name: 'Synthetic process existing recording' }));
 await fireEvent.click(screen.getByRole('button', { name: 'Retry Save Draft' }));
 await vi.waitFor(() => expect(h.retry).toHaveBeenCalledWith('HELD'));
 expect(h.list).toHaveBeenCalledWith('PIPELINE', false);
 expect(h.inference).toHaveBeenCalledTimes(0);
 expect(h.success).toHaveBeenCalled();
});
it('R6 real retry route reports no retained job truthfully, never inference or success', async () => {
 h.list.mockResolvedValue([]); render(RecordTab);
 await fireEvent.click(screen.getByRole('button', { name: 'Synthetic process existing recording' }));
 await fireEvent.click(screen.getByRole('button', { name: 'Retry Save Draft' }));
 await vi.waitFor(() => expect(h.error).toHaveBeenCalledWith(expect.stringContaining('No unsaved')));
 expect(h.retry).not.toHaveBeenCalled(); expect(h.success).not.toHaveBeenCalled(); expect(h.inference).not.toHaveBeenCalled();
});
