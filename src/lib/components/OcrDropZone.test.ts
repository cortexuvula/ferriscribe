// @vitest-environment jsdom
import { render, screen, fireEvent, waitFor, cleanup } from '@testing-library/svelte';
import { beforeEach, afterEach, describe, expect, it, vi } from 'vitest';
import OcrDropZone from './OcrDropZone.svelte';
import { open } from '@tauri-apps/plugin-dialog';

type DragDropPayload = { type: 'enter' | 'over' | 'leave' } | { type: 'drop'; paths: string[] };
type DragDropHandler = (event: { payload: DragDropPayload }) => void;

const dragHandlers = vi.hoisted(() => [] as DragDropHandler[]);

vi.mock('@tauri-apps/plugin-dialog', () => ({
  open: vi.fn(),
}));

vi.mock('@tauri-apps/api/webview', () => ({
  getCurrentWebview: () => ({
    onDragDropEvent: vi.fn(async (cb: DragDropHandler) => {
      dragHandlers.push(cb);
      return () => {
        const idx = dragHandlers.indexOf(cb);
        if (idx >= 0) dragHandlers.splice(idx, 1);
      };
    }),
  }),
}));

beforeEach(() => {
  vi.clearAllMocks();
  dragHandlers.length = 0;
  vi.spyOn(console, 'error').mockImplementation(() => {});
});

afterEach(cleanup);

describe('OcrDropZone', () => {
  it('opens the file picker on Enter and Space keys and prevents default on Space', async () => {
    vi.mocked(open).mockResolvedValue(['/tmp/report.pdf']);
    const onOcrFilesSelected = vi.fn();

    render(OcrDropZone, {
      props: {
        ocrFiles: [],
        ocrText: '',
        ocrLoading: false,
        onOcrFilesSelected,
        onOcrTextChange: vi.fn(),
        onRemoveOcrFile: vi.fn(),
      },
    });

    const dropzone = screen.getByRole('button', { name: /Drop documents here/ });

    await fireEvent.keyDown(dropzone, { key: 'Enter' });
    await waitFor(() => expect(open).toHaveBeenCalledTimes(1));
    expect(onOcrFilesSelected).toHaveBeenCalledWith(['/tmp/report.pdf']);

    const spaceEvent = new KeyboardEvent('keydown', { key: ' ', bubbles: true, cancelable: true });
    dropzone.dispatchEvent(spaceEvent);
    expect(spaceEvent.defaultPrevented).toBe(true);
    await waitFor(() => expect(open).toHaveBeenCalledTimes(2));
  });

  it('L8: guards against rapid double-click browse re-entrancy', async () => {
    let resolvePicker!: (v: string[] | null) => void;
    vi.mocked(open).mockImplementation(() => new Promise((res) => (resolvePicker = res)));
    const onOcrFilesSelected = vi.fn();

    render(OcrDropZone, {
      props: {
        ocrFiles: [],
        ocrText: '',
        ocrLoading: false,
        onOcrFilesSelected,
        onOcrTextChange: vi.fn(),
        onRemoveOcrFile: vi.fn(),
      },
    });

    const dropzone = screen.getByRole('button', { name: /Drop documents here/ });
    await fireEvent.click(dropzone);
    await fireEvent.click(dropzone);

    expect(open).toHaveBeenCalledTimes(1);
    resolvePicker(['/tmp/one.pdf']);
    await waitFor(() => expect(onOcrFilesSelected).toHaveBeenCalledWith(['/tmp/one.pdf']));
  });

  it('Imp #11: surfaces unsupported file notice on drop while forwarding supported files', async () => {
    const onOcrFilesSelected = vi.fn();

    render(OcrDropZone, {
      props: {
        ocrFiles: [],
        ocrText: '',
        ocrLoading: false,
        onOcrFilesSelected,
        onOcrTextChange: vi.fn(),
        onRemoveOcrFile: vi.fn(),
      },
    });

    await waitFor(() => expect(dragHandlers).toHaveLength(1));

    dragHandlers[0]({
      payload: {
        type: 'drop',
        paths: ['/tmp/notes.rtf', '/tmp/photo.heic', '/tmp/labs.pdf'],
      },
    });

    await waitFor(() => {
      const notice = screen.getByRole('status');
      expect(notice.textContent).toContain('2 unsupported files skipped');
      expect(notice.textContent).toContain('.rtf');
      expect(notice.textContent).toContain('.heic');
    });
    expect(onOcrFilesSelected).toHaveBeenCalledWith(['/tmp/labs.pdf']);
  });

  it('M1 & Imp #5: renders per-file Remove aria-labels and error chip details', async () => {
    const onRemoveOcrFile = vi.fn();
    render(OcrDropZone, {
      props: {
        ocrFiles: [
          { id: '1', filename: 'labs.pdf', status: 'done', pageCount: 2, text: 'CBC' },
          {
            id: '2',
            filename: 'bad.pdf',
            status: 'error',
            pageCount: 0,
            error: 'File too large (120 MB)',
          },
        ],
        ocrText: '--- labs.pdf ---\nCBC',
        ocrLoading: false,
        onOcrFilesSelected: vi.fn(),
        onOcrTextChange: vi.fn(),
        onRemoveOcrFile,
      },
    });

    expect(screen.getByRole('alert').textContent).toContain('bad.pdf: File too large (120 MB)');
    const removeBtn = screen.getByRole('button', { name: 'Remove labs.pdf' });
    await fireEvent.click(removeBtn);
    expect(onRemoveOcrFile).toHaveBeenCalledWith('1');
  });
});
