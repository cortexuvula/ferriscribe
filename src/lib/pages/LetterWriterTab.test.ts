// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const mockGenerateLetterFromDocument = vi.fn();
const mockCancelLetterWriter = vi.fn();
const mockOcrDocuments = vi.fn();
const mockWriteText = vi.fn(async () => {});
const mockDialogOpen = vi.fn(async () => ['/tmp/dropped.pdf']);

let dragDropHandler: ((event: { payload: { type: string; paths?: string[] } }) => void) | null = null;
const mockDragDropUnlisten = vi.fn();

let progressHandler: ((event: { payload: unknown }) => void) | null = null;
const mockProgressUnlisten = vi.fn();
const mockListen = vi.fn(async (eventName: string, cb: (event: { payload: unknown }) => void) => {
  if (eventName === 'letter-writer-progress') {
    progressHandler = cb;
    return mockProgressUnlisten;
  }
  return vi.fn();
});

vi.mock('@tauri-apps/api/event', () => ({
  listen: (...args: unknown[]) => mockListen(...(args as [string, (e: { payload: unknown }) => void])),
}));

vi.mock('@tauri-apps/api/webview', () => ({
  getCurrentWebview: () => ({
    onDragDropEvent: vi.fn(async (cb: (event: { payload: { type: string; paths?: string[] } }) => void) => {
      dragDropHandler = cb;
      return mockDragDropUnlisten;
    }),
  }),
}));

vi.mock('@tauri-apps/plugin-dialog', () => ({
  open: (...args: unknown[]) => mockDialogOpen(...(args as [])),
}));

vi.mock('@tauri-apps/plugin-clipboard-manager', () => ({
  writeText: (...args: unknown[]) => mockWriteText(...(args as [])),
}));

vi.mock('../api/generation', () => ({
  generateLetterFromDocument: (...args: unknown[]) => mockGenerateLetterFromDocument(...args),
  cancelLetterWriter: (...args: unknown[]) => mockCancelLetterWriter(...args),
}));

vi.mock('../api/ocr', () => ({
  ocrDocuments: (...args: unknown[]) => mockOcrDocuments(...args),
  cancelOcrDocuments: vi.fn().mockResolvedValue(undefined),
}));

import LetterWriterTab from './LetterWriterTab.svelte';
import { letterWriter } from '../stores/letterWriter.svelte';

beforeEach(() => {
  vi.clearAllMocks();
  dragDropHandler = null;
  progressHandler = null;
  letterWriter.handleClearAll();
});

afterEach(() => {
  letterWriter.detachProgressListener();
  cleanup();
});

describe('LetterWriterTab component', () => {
  it('renders waiting messages and fallback until streaming starts, with Cancel still available', async () => {
    let resolveGen!: (text: string) => void;
    mockGenerateLetterFromDocument.mockReturnValue(new Promise<string>((resolve) => { resolveGen = resolve; }));
    letterWriter.pastedText = 'Synthetic source';
    render(LetterWriterTab);
    await fireEvent.click(screen.getByRole('button', { name: /Generate letter/i }));
    await waitFor(() => expect(progressHandler).not.toBeNull());

    progressHandler!({ payload: { phase: 'waiting', statusMessage: 'AI server busy (retry 1)' } });
    await waitFor(() => expect(screen.getByRole('status').textContent).toContain('AI server busy (retry 1)'));
    expect(screen.getByRole('button', { name: 'Cancel' })).toBeTruthy();
    progressHandler!({ payload: { phase: 'waiting' } });
    await screen.findByText('Waiting for local AI server…');
    progressHandler!({ payload: { phase: 'streaming', tokensGenerated: 10, elapsedMs: 1000 } });
    await waitFor(() => expect(screen.getByRole('status').textContent).toContain('Writing… 10 tokens'));
    expect(screen.queryByText('Waiting for local AI server…')).toBeNull();

    resolveGen('Synthetic letter');
    await waitFor(() => expect(letterWriter.generating).toBe(false));
  });

  it('provides accessible labels on paste and output textareas and disables generate until source text exists', async () => {
    render(LetterWriterTab);
    const paste = screen.getByLabelText('Paste source text') as HTMLTextAreaElement;
    const generateBtn = screen.getByRole('button', { name: /Generate letter/i }) as HTMLButtonElement;

    expect(generateBtn.disabled).toBe(true);

    await fireEvent.input(paste, { target: { value: 'Consult summary from Dr. Adams' } });
    expect(generateBtn.disabled).toBe(false);

    mockGenerateLetterFromDocument.mockResolvedValueOnce('Dear Dr. Adams,\n\nThank you.');
    await fireEvent.click(generateBtn);

    const output = (await screen.findByLabelText('Generated letter')) as HTMLTextAreaElement;
    expect(output.value).toBe('Dear Dr. Adams,\n\nThank you.');
    expect(output.disabled).toBe(false);
  });

  it('disables output textarea and OCR dropzone mid-generation, shows live progress, and supports Cancel', async () => {
    let rejectGen!: (err: unknown) => void;
    mockGenerateLetterFromDocument.mockReturnValue(
      new Promise<string>((_res, rej) => (rejectGen = rej)),
    );
    mockCancelLetterWriter.mockResolvedValue(true);

    letterWriter.pastedText = 'Source notes';
    letterWriter.output = 'Previous manual edits';

    render(LetterWriterTab);
    await waitFor(() => expect(dragDropHandler).not.toBeNull());

    await fireEvent.click(screen.getByRole('button', { name: /Generate letter/i }));

    // Output textarea is disabled so edits cannot be typed and overwritten mid-generation.
    const output = screen.getByLabelText('Generated letter') as HTMLTextAreaElement;
    expect(output.disabled).toBe(true);

    // OcrDropZone ignores both click-to-browse and native file drops while generating.
    const dropzone = screen.getByRole('button', { name: /Drop documents here/i });
    expect(dropzone.getAttribute('aria-disabled')).toBe('true');
    await fireEvent.click(dropzone);
    expect(mockDialogOpen).not.toHaveBeenCalled();

    dragDropHandler!({ payload: { type: 'drop', paths: ['/tmp/sneaky.pdf'] } });
    expect(mockOcrDocuments).not.toHaveBeenCalled();

    // Live progress events render in status region.
    await waitFor(() => expect(progressHandler).not.toBeNull());
    progressHandler!({ payload: { phase: 'thinking', thinkingTokens: 18 } });
    await waitFor(() => expect(screen.getByRole('status').textContent).toContain('Thinking… 18 tokens'));

    progressHandler!({ payload: { phase: 'streaming', tokensGenerated: 64, elapsedMs: 1000 } });
    await waitFor(() => expect(screen.getByRole('status').textContent).toContain('Writing… 64 tokens'));

    // Cancel invokes cancel_letter_writer and preserves previous manual output.
    const cancelBtn = screen.getByRole('button', { name: 'Cancel' });
    await fireEvent.click(cancelBtn);
    expect(mockCancelLetterWriter).toHaveBeenCalledTimes(1);

    rejectGen({ kind: 'Cancelled', message: 'Cancelled by user' });
    await waitFor(() => expect(output.disabled).toBe(false));
    expect(output.value).toBe('Previous manual edits');
    expect(screen.queryByRole('alert')).toBeNull();
    expect(mockProgressUnlisten).toHaveBeenCalled();
  });

  it('cleans up the letter-writer-progress listener on unmount', async () => {
    let resolveGen!: (v: string) => void;
    mockGenerateLetterFromDocument.mockReturnValue(new Promise<string>((r) => (resolveGen = r)));
    letterWriter.pastedText = 'Source notes';

    const view = render(LetterWriterTab);
    await fireEvent.click(screen.getByRole('button', { name: /Generate letter/i }));
    await waitFor(() => expect(progressHandler).not.toBeNull());

    view.unmount();
    expect(mockProgressUnlisten).toHaveBeenCalledTimes(1);

    // Settle the pending promise cleanly after unmount.
    resolveGen('Completed in background');
    await waitFor(() => expect(letterWriter.generating).toBe(false));
  });

  it('resets copyStatus and form state on Clear', async () => {
    letterWriter.pastedText = 'Notes';
    letterWriter.output = 'Generated letter body';
    render(LetterWriterTab);

    await fireEvent.click(screen.getByRole('button', { name: 'Copy' }));
    await waitFor(() => expect(screen.getByRole('button', { name: 'Copied ✓' })).toBeTruthy());

    await fireEvent.click(screen.getByRole('button', { name: 'Clear' }));
    expect(letterWriter.copyStatus).toBe('idle');
    expect(letterWriter.output).toBe('');
    expect(letterWriter.pastedText).toBe('');
  });
});
