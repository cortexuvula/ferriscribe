// @vitest-environment jsdom
/**
 * GeneratedDraftsBanner — Stage17 E2 conflict-draft review UI (W1).
 *
 * Facts pinned:
 *   - Renders only for a selected recording WITH reviewable drafts, with
 *     role=region, an accessible label, and the device-local
 *     encrypted-backup notice always visible.
 *   - Unapplied drafts expose Preview / Apply Draft / Dismiss Draft;
 *     `preservation_failed` entries expose Retry Save Draft.
 *   - Preview opens a labelled dialog showing current clinician text vs
 *     the retained draft, and Escape closes it.
 *   - Buttons are natively keyboard-reachable (no tabindex removal) and
 *     every control carries an aria-label.
 *   - Styling rides the app's light/dark token set (var(--*) only) — the
 *     token sheet defines both [data-theme='light'] and [data-theme='dark'].
 */
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, cleanup, fireEvent } from '@testing-library/svelte';
import { readFileSync } from 'node:fs';
import { tick } from 'svelte';
import GeneratedDraftsBanner from './GeneratedDraftsBanner.svelte';
import { editorFrontier } from '../stores/editorFrontier';
import type { DraftSummary } from '../stores/generatedDrafts.svelte';

const applyMock = vi.fn(async (..._a: any[]): Promise<null> => null);
const dismissMock = vi.fn(async (..._a: any[]): Promise<void> => {});
const retrySaveMock = vi.fn(async (..._a: any[]): Promise<void> => {});
const discardRetryMock = vi.fn(async (_d: DraftSummary): Promise<boolean> => true);
const detailMock = vi.fn(async (..._a: any[]): Promise<unknown> => null);
const loadMock = vi.fn(async (..._a: any[]): Promise<void> => {});
let inspectionValid = true;

vi.mock('../stores/generatedDrafts.svelte', () => ({
  generatedDrafts: {
    get reviewable() {
      return draftFixtures.filter(
        (d) => d.lifecycleState === 'unapplied' || d.lifecycleState === 'preservation_failed',
      );
    },
    inspect: (d: DraftSummary) => ({ draftId: d.draftId, recordingId: selectedRecording.id, incarnation: 'inc', field: d.field, text: selectedRecording.soap_note, generation: '4', frontier: {} }),
    inspectionCurrent: (i: any) => inspectionValid && i.recordingId === selectedRecording.id,
    invalidateInspection: vi.fn(),
    apply: (...a: any[]) => applyMock(...a),
    dismiss: (...a: any[]) => dismissMock(...a),
    retrySave: (...a: any[]) => retrySaveMock(...a),
    discardRetry: (d: DraftSummary) => discardRetryMock(d),
    detail: (...a: any[]) => detailMock(...a),
    load: (...a: any[]) => loadMock(...a),
  },
}));

const selectedRecording = { id: 'rec-1', soap_note: 'Clinician text', transcript: null };
vi.mock('../stores/recordings.svelte', () => ({
  recordings: {
    get selectedRecording() {
      return selectedRecording;
    },
  },
}));

let draftFixtures: DraftSummary[] = [];

beforeEach(() => {
  cleanup();
  draftFixtures = [];
  inspectionValid = true;
  applyMock.mockClear();
  dismissMock.mockClear();
  retrySaveMock.mockClear();
  discardRetryMock.mockClear();
  detailMock.mockClear();
  loadMock.mockClear();
});

function draft(overrides: Partial<DraftSummary>): DraftSummary {
  return {
    draftId: 'd-1',
    jobId: 'job-1',
    recordingId: 'rec-1',
    field: 'soap_note',
    docType: 'soap',
    bodyPreview: 'Generated SOAP preview',
    conflictReason: 'target_modified_since_start',
    lifecycleState: 'unapplied',
    source: 'db',
    createdAt: '2026-11-15T00:00:00Z',
    resolvedAt: null,
    capturedTargetGeneration: '3',
    observedTargetGeneration: '4',
    providerName: 'ollama',
    modelName: 'llama3',
    ...overrides,
  };
}

describe('GeneratedDraftsBanner — presence and ARIA', () => {
  it('renders nothing without reviewable drafts', () => {
    const { container } = render(GeneratedDraftsBanner);
    expect(container.querySelector('[data-testid="generated-drafts-banner"]')).toBeNull();
  });

  it('renders a labelled region with the device-local notice for unapplied drafts', () => {
    draftFixtures = [draft({})];
    render(GeneratedDraftsBanner);
    const region = screen.getByRole('region', { name: 'Generated drafts kept for review' });
    expect(region).toBeTruthy();
    const notice = screen.getByTestId('device-local-notice');
    expect(notice.textContent).toContain('encrypted on this device');
    expect(notice.textContent).toContain('never synced automatically');
  });

  it('exposes Preview / Apply Draft / Dismiss Draft for unapplied drafts with aria-labels', () => {
    draftFixtures = [draft({ field: 'soap_note' })];
    render(GeneratedDraftsBanner);
    expect(screen.getByRole('button', { name: 'Preview kept SOAP note draft' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Apply kept SOAP note draft' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Dismiss kept SOAP note draft' })).toBeTruthy();
  });

  it('exposes Retry Save Draft and Discard Draft (not Apply) for preservation_failed session entries', () => {
    draftFixtures = [draft({ lifecycleState: 'preservation_failed', source: 'retry_memory', jobId: 'job-9', draftId: '' })];
    render(GeneratedDraftsBanner);
    expect(screen.getByRole('button', { name: 'Retry saving the unsaved SOAP note draft' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Discard unsaved SOAP note draft' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Apply kept SOAP note draft' })).toBeNull();
    expect(screen.getByRole('status').textContent).toContain('Not saved yet');
  });
});

describe('GeneratedDraftsBanner — preview, actions, keyboard', () => {
  it('preview shows current clinician text vs the retained draft, and Escape closes it', async () => {
    draftFixtures = [draft({})];
    detailMock.mockResolvedValue({
      draftId: 'd-1',
      jobId: 'job-1',
      recordingId: 'rec-1',
      incarnation: 'inc',
      field: 'soap_note',
      docType: 'soap',
      body: 'Generated SOAP body',
      boundMetadataJson: '{}',
      capturedTargetGeneration: '3',
      capturedInputsJson: '{}',
      observedTargetGeneration: '4',
      providerName: 'ollama',
      modelName: 'llama3',
      conflictReason: 'target_modified_since_start',
      lifecycleState: 'unapplied',
      createdAt: '2026-11-15T00:00:00Z',
      resolvedAt: null,
      appliedOperationId: null,
      appliedResultGeneration: null,
      deviceLocalNotice: 'n',
    });
    render(GeneratedDraftsBanner);
    await fireEvent.click(screen.getByRole('button', { name: 'Preview kept SOAP note draft' }));
    const dialog = await screen.findByRole('dialog');
    expect(dialog.getAttribute('aria-label')).toContain('SOAP note');
    expect(screen.getByLabelText('Current clinician text').textContent).toContain('Clinician text');
    expect(screen.getByLabelText('Generated draft text').textContent).toContain('Generated SOAP body');

    await fireEvent.keyDown(window, { key: 'Escape' });
    expect(screen.queryByRole('dialog')).toBeNull();
  });

  it('Apply Draft and Dismiss Draft call the store actions with the draft', async () => {
    draftFixtures = [draft({})];
    render(GeneratedDraftsBanner);
    detailMock.mockResolvedValue({ ...draft({}), incarnation: 'inc', body: 'Full generated body' });
    expect((screen.getByRole('button', { name: 'Apply kept SOAP note draft' }) as HTMLButtonElement).disabled).toBe(true);
    await fireEvent.click(screen.getByRole('button', { name: 'Preview kept SOAP note draft' }));
    await screen.findByRole('dialog');
    await fireEvent.click(screen.getByRole('button', { name: 'Apply kept SOAP note draft' }));
    expect(applyMock).toHaveBeenCalledTimes(1);
    expect(applyMock.mock.calls[0]?.[0]?.jobId).toBe('job-1');
    await fireEvent.click(screen.getByRole('button', { name: 'Dismiss kept SOAP note draft' }));
    expect(dismissMock).toHaveBeenCalledTimes(1);
    expect(dismissMock.mock.calls[0]?.[0]?.draftId).toBe('d-1');
  });

  it('Retry Save Draft and Discard Draft call the store actions with the job id and disable while busy', async () => {
    draftFixtures = [draft({ lifecycleState: 'preservation_failed', source: 'retry_memory', jobId: 'job-9', draftId: '' })];
    render(GeneratedDraftsBanner);
    await fireEvent.click(screen.getByRole('button', { name: 'Retry saving the unsaved SOAP note draft' }));
    expect(retrySaveMock).toHaveBeenCalledTimes(1);
    expect(retrySaveMock.mock.calls[0]?.[0]?.jobId).toBe('job-9');

    let resolveDiscard!: (v: boolean) => void;
    discardRetryMock.mockImplementationOnce(() => new Promise<boolean>((r) => { resolveDiscard = r; }));
    const retryBtn = screen.getByRole('button', { name: 'Retry saving the unsaved SOAP note draft' }) as HTMLButtonElement;
    const discardBtn = screen.getByRole('button', { name: 'Discard unsaved SOAP note draft' }) as HTMLButtonElement;
    await fireEvent.click(discardBtn);
    expect(discardRetryMock).toHaveBeenCalledTimes(1);
    expect(discardRetryMock.mock.calls[0]?.[0]?.jobId).toBe('job-9');
    expect(discardBtn.disabled).toBe(true);
    expect(retryBtn.disabled).toBe(true);
    resolveDiscard(true);
    await vi.waitFor(() => expect(discardBtn.disabled).toBe(false));
  });

  it('action buttons remain native keyboard-reachable (no negative tabindex)', () => {
    draftFixtures = [draft({}), draft({ field: 'referral', jobId: 'job-2', draftId: 'd-2' })];
    render(GeneratedDraftsBanner);
    const buttons = screen.getAllByRole('button');
    expect(buttons.length).toBeGreaterThanOrEqual(6);
    for (const b of buttons) {
      expect(b.getAttribute('tabindex')).not.toBe('-1');
    }
  });
});

describe('GeneratedDraftsBanner — light/dark token styling', () => {
  it('styles use only app CSS variables, and the token sheet defines light AND dark palettes', () => {
    // vitest's import.meta.url is not a file:// URL under jsdom — read
    // from the project root (vitest cwd) instead.
    const css = readFileSync('src/app.css', 'utf8');
    expect(css).toContain("[data-theme='light']");
    expect(css).toContain("[data-theme='dark']");
    // The component source must not hard-code colors: every color-bearing
    // declaration rides a token variable.
    const svelte = readFileSync('src/lib/components/GeneratedDraftsBanner.svelte', 'utf8');
    const styleBlock = svelte.slice(svelte.indexOf('<style>'));
    const colorLiterals = styleBlock.match(/#[0-9a-fA-F]{3,8}\b/g) ?? [];
    // Fallback hexes inside var(..., #fallback) are permitted ONLY as the
    // second argument of a token lookup — any other hex is a hard-coded
    // color that breaks the dark theme.
    for (const literal of colorLiterals) {
      const idx = styleBlock.indexOf(literal);
      const lineStart = styleBlock.lastIndexOf('\n', idx) + 1;
      const line = styleBlock.slice(lineStart, styleBlock.indexOf('\n', idx)).trim();
      const before = line.slice(0, line.indexOf(literal));
      // A hex is legal ONLY inside a token fallback: var(--token, #hex).
      if (!before.includes('var(--')) {
        throw new Error(`hard-coded color ${literal} outside a token fallback: ${line}`);
      }
    }
    expect(styleBlock).toContain('var(--warning');
    expect(styleBlock).toContain('var(--accent');
  });
});

describe('GeneratedDraftsBanner — R5 selection fencing', () => {
  it('recording A preview must not render recording B text after selection changes mid-detail', async () => {
    draftFixtures = [draft({}), draft({ draftId: 'd-2', jobId: 'job-2', recordingId: 'rec-2' })];
    let resolve!: (v: unknown) => void;
    detailMock.mockImplementationOnce(() => new Promise((r) => (resolve = r)));
    render(GeneratedDraftsBanner);
    await fireEvent.click(screen.getAllByRole('button', { name: 'Preview kept SOAP note draft' })[0]!);
    const prevId = selectedRecording.id;
    const prevText = selectedRecording.soap_note;
    (selectedRecording as any).id = 'rec-2';
    (selectedRecording as any).soap_note = 'Recording B clinician text';
    resolve({ ...draft({}), body: 'Recording A generated body', incarnation: 'inc' });
    const dlg = await screen.findByRole('dialog').catch(() => null);
    const current = dlg ? screen.getByLabelText('Current clinician text').textContent : '';
    (selectedRecording as any).id = prevId;
    (selectedRecording as any).soap_note = prevText;
    expect(
      current,
      'recording A draft must never be compared against recording B text',
    ).not.toContain('Recording B clinician text');
  });
});

describe('GeneratedDraftsBanner — Stage17 UI-repair-2999 (UI-E2-1/2/3)', () => {
  it('UI-E2-3: restores focus to the triggering Preview button on Escape AND on Close (Esc), without stealing focus on background invalidation', async () => {
    draftFixtures = [draft({})];
    detailMock.mockResolvedValue({
      draftId: 'd-1',
      jobId: 'job-1',
      recordingId: 'rec-1',
      incarnation: 'inc',
      field: 'soap_note',
      docType: 'soap',
      body: 'Generated SOAP body',
      boundMetadataJson: '{}',
      capturedTargetGeneration: '3',
      capturedInputsJson: '{}',
      observedTargetGeneration: '4',
      providerName: 'ollama',
      modelName: 'llama3',
      conflictReason: 'target_modified_since_start',
      lifecycleState: 'unapplied',
      createdAt: '2026-11-15T00:00:00Z',
      resolvedAt: null,
      appliedOperationId: null,
      appliedResultGeneration: null,
      deviceLocalNotice: 'n',
    });

    render(GeneratedDraftsBanner);
    const previewBtn = screen.getByRole('button', { name: 'Preview kept SOAP note draft' });
    previewBtn.focus();
    await fireEvent.click(previewBtn);
    await screen.findByRole('dialog');

    const closeBtn = screen.getByRole('button', { name: 'Close draft preview' });
    closeBtn.focus();
    expect(document.activeElement).toBe(closeBtn);

    // Path 1: Escape key from inside dialog restores focus to Preview button
    await fireEvent.keyDown(window, { key: 'Escape' });
    expect(screen.queryByRole('dialog')).toBeNull();
    expect(document.activeElement).toBe(previewBtn);

    // Path 2: Activating Close (Esc) button restores focus to Preview button
    await fireEvent.click(previewBtn);
    await screen.findByRole('dialog');
    const closeBtn2 = screen.getByRole('button', { name: 'Close draft preview' });
    closeBtn2.focus();
    await fireEvent.click(closeBtn2);
    expect(screen.queryByRole('dialog')).toBeNull();
    expect(document.activeElement).toBe(previewBtn);

    // Guard: background invalidation closes preview without stealing focus from editor/input
    const externalInput = document.createElement('input');
    document.body.appendChild(externalInput);
    try {
      await fireEvent.click(previewBtn);
      await screen.findByRole('dialog');
      externalInput.focus();
      expect(document.activeElement).toBe(externalInput);
      inspectionValid = false;
      editorFrontier.adoptIdentity({
        appEpoch: 'ep-1',
        sessionId: 'sess-1',
        recordingId: 'rec-1',
        incarnation: 'inc-next',
        generations: {
          transcript: '1',
          soap_note: '5',
          referral: '1',
          letter: '1',
          peer_discussion: '1',
          chat: '1',
          synopsis: '1',
        },
      });
      await tick();
      expect(screen.queryByRole('dialog')).toBeNull();
      expect(document.activeElement).toBe(externalInput);
    } finally {
      externalInput.remove();
      editorFrontier.resetForTests();
    }
  });

  it('UI-E2-1 & UI-E2-2: banner/editor containment rules exist and E2 text/button tokens clear >=4.5:1 in both themes', () => {
    const appCss = readFileSync('src/app.css', 'utf8');
    const bannerCss = readFileSync('src/lib/components/GeneratedDraftsBanner.svelte', 'utf8');
    const editorCss = readFileSync('src/lib/pages/EditorTab.svelte', 'utf8');
    const pipelineCss = readFileSync('src/lib/pages/record/PipelineStatus.svelte', 'utf8');

    expect(bannerCss).toMatch(/\.drafts-banner\s*\{[\s\S]*?overflow-y:\s*auto/);
    expect(editorCss).toMatch(/\.editor-tab\s*\{[\s\S]*?overflow-y:\s*auto/);

    const lum = (hex: string) => {
      const h = hex.replace('#', '');
      const ch = [0, 2, 4].map((i) => {
        const c = parseInt(h.slice(i, i + 2), 16) / 255;
        return c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
      });
      return 0.2126 * ch[0]! + 0.7152 * ch[1]! + 0.0722 * ch[2]!;
    };
    const ratio = (fg: string, bg: string) => {
      const [hi, lo] = [lum(fg), lum(bg)].sort((a, b) => b - a);
      return (hi! + 0.05) / (lo! + 0.05);
    };
    const tok = (theme: 'light' | 'dark', name: string) => {
      const re = theme === 'light' ? /\[data-theme='light'\]\s*\{([\s\S]*?)\}/ : /\[data-theme='dark'\]\s*\{([\s\S]*?)\}/;
      const block = appCss.match(re)![1]!;
      return block.match(new RegExp(`--${name}:\\s*(#[0-9a-fA-F]{6})`))![1]!;
    };

    for (const theme of ['light', 'dark'] as const) {
      expect(ratio(tok(theme, 'text-secondary'), tok(theme, 'bg-card'))).toBeGreaterThanOrEqual(4.5);
      expect(ratio(tok(theme, 'text-inverse'), tok(theme, 'accent-solid'))).toBeGreaterThanOrEqual(4.5);
    }
    expect(pipelineCss).toContain('var(--warning-text');
    expect(pipelineCss).toContain('var(--danger-text');
    expect(pipelineCss).toContain('var(--accent-solid');
  });
});

describe('GeneratedDraftsBanner — Stage17 W1-correction-2999 (R9-W1)', () => {
  it('R9-W1: Escape with editor or external input focused closes preview without stealing focus, keeps typed text, and Space does not reopen preview', async () => {
    draftFixtures = [draft({})];
    detailMock.mockResolvedValue({
      draftId: 'd-1',
      jobId: 'job-1',
      recordingId: 'rec-1',
      incarnation: 'inc',
      field: 'soap_note',
      docType: 'soap',
      body: 'Generated SOAP body',
      boundMetadataJson: '{}',
      capturedTargetGeneration: '3',
      capturedInputsJson: '{}',
      observedTargetGeneration: '4',
      providerName: 'ollama',
      modelName: 'llama3',
      conflictReason: 'target_modified_since_start',
      lifecycleState: 'unapplied',
      createdAt: '2026-11-15T00:00:00Z',
      resolvedAt: null,
      appliedOperationId: null,
      appliedResultGeneration: null,
      deviceLocalNotice: 'n',
    });

    const editorHost = document.createElement('div');
    const editorSurface = document.createElement('div');
    editorSurface.className = 'rich-editor-area';
    editorSurface.tabIndex = 0;
    editorSurface.textContent = 'Clinician note ';
    const externalInput = document.createElement('input');
    externalInput.type = 'text';
    externalInput.setAttribute('aria-label', 'External editor input');
    externalInput.value = 'Initial text ';
    editorHost.append(editorSurface, externalInput);
    document.body.appendChild(editorHost);

    try {
      render(GeneratedDraftsBanner);
      const previewBtn = screen.getByRole('button', { name: 'Preview kept SOAP note draft' });

      // 1. External input focused with preview open -> Escape keeps input focus, typing lands, Space does not reopen
      await fireEvent.click(previewBtn);
      await screen.findByRole('dialog');
      externalInput.focus();
      expect(document.activeElement).toBe(externalInput);

      await fireEvent.keyDown(externalInput, { key: 'Escape', bubbles: true });
      await tick();
      expect(screen.queryByRole('dialog')).toBeNull();
      expect(document.activeElement).toBe(externalInput);
      expect(document.activeElement).not.toBe(previewBtn);

      // Simulate typing into whichever element currently holds focus
      const activeForTyping = document.activeElement;
      if (activeForTyping === externalInput) {
        externalInput.value += 'ZQX';
        await fireEvent.input(externalInput);
      }
      expect(externalInput.value).toBe('Initial text ZQX');

      // Simulate pressing Space on the active element (native button activation if focus jumped to Preview)
      const activeForSpace = document.activeElement as HTMLElement;
      const spaceAllowed = await fireEvent.keyDown(activeForSpace, { key: ' ', code: 'Space', bubbles: true });
      if (spaceAllowed && activeForSpace instanceof HTMLButtonElement) {
        await fireEvent.click(activeForSpace);
      } else if (activeForSpace === externalInput) {
        externalInput.value += ' ';
        await fireEvent.input(externalInput);
      }
      await tick();
      expect(screen.queryByRole('dialog')).toBeNull();
      expect(externalInput.value).toBe('Initial text ZQX ');

      // 2. RichEditor surface focused with preview open -> Escape closes preview and leaves editor focused
      await fireEvent.click(previewBtn);
      await screen.findByRole('dialog');
      editorSurface.focus();
      expect(document.activeElement).toBe(editorSurface);

      await fireEvent.keyDown(editorSurface, { key: 'Escape', bubbles: true });
      await tick();
      expect(screen.queryByRole('dialog')).toBeNull();
      expect(document.activeElement).toBe(editorSurface);
      expect(document.activeElement).not.toBe(previewBtn);
    } finally {
      editorHost.remove();
    }
  });

  it('#11-9: dismissing the currently previewed draft closes the preview drawer even when other drafts remain', async () => {
    draftFixtures = [
      draft({ draftId: 'd-1', jobId: 'job-1', field: 'soap_note' }),
      draft({ draftId: 'd-2', jobId: 'job-2', field: 'referral' }),
    ];
    detailMock.mockResolvedValue({
      ...draft({ draftId: 'd-1', jobId: 'job-1', field: 'soap_note' }),
      incarnation: 'inc',
      body: 'Dismissed draft PHI body',
    });
    dismissMock.mockImplementationOnce(async (d: DraftSummary) => {
      draftFixtures = draftFixtures.filter((x) => x.draftId !== d.draftId);
    });

    render(GeneratedDraftsBanner);
    await fireEvent.click(screen.getByRole('button', { name: 'Preview kept SOAP note draft' }));
    await screen.findByRole('dialog');
    expect(screen.getByLabelText('Generated draft text').textContent).toContain('Dismissed draft PHI body');

    await fireEvent.click(screen.getByRole('button', { name: 'Dismiss kept SOAP note draft' }));
    await tick();
    expect(dismissMock).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole('dialog')).toBeNull();
  });
});
