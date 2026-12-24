// @vitest-environment jsdom
import { render, screen, fireEvent, waitFor, cleanup } from '@testing-library/svelte';
import { beforeEach, afterEach, describe, expect, it, vi } from 'vitest';
import OcrDropZone from './OcrDropZone.svelte';
import { open } from '@tauri-apps/plugin-dialog';
import { pushOverlay } from '../stores/overlay';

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

  it('marks the OCR preview textarea readonly while ocrLoading is true', () => {
    const { rerender } = render(OcrDropZone, {
      props: {
        ocrFiles: [{ id: '1', filename: 'scan.pdf', status: 'loading', pageCount: 0 }],
        ocrText: '',
        ocrLoading: true,
        onOcrFilesSelected: vi.fn(),
        onOcrTextChange: vi.fn(),
        onRemoveOcrFile: vi.fn(),
      },
    });

    const textarea = screen.getByLabelText('Extracted OCR text') as HTMLTextAreaElement;
    expect(textarea.readOnly).toBe(true);

    rerender({
      ocrFiles: [{ id: '1', filename: 'scan.pdf', status: 'done', pageCount: 1, text: 'CBC' }],
      ocrText: '--- scan.pdf ---\nCBC',
      ocrLoading: false,
      onOcrFilesSelected: vi.fn(),
      onOcrTextChange: vi.fn(),
      onRemoveOcrFile: vi.fn(),
    });
    expect(textarea.readOnly).toBe(false);
  });

  it('ignores native OS drops while disabled or while any modal overlay is open', async () => {
    const onOcrFilesSelected = vi.fn();

    const { rerender } = render(OcrDropZone, {
      props: {
        ocrFiles: [],
        ocrText: '',
        ocrLoading: false,
        disabled: true,
        onOcrFilesSelected,
        onOcrTextChange: vi.fn(),
        onRemoveOcrFile: vi.fn(),
      },
    });

    await waitFor(() => expect(dragHandlers).toHaveLength(1));

    // Disabled blocks drops.
    dragHandlers[0]({ payload: { type: 'drop', paths: ['/tmp/blocked.pdf'] } });
    expect(onOcrFilesSelected).not.toHaveBeenCalled();

    // Enabled, but an overlay modal is open -> blocks drops.
    await rerender({
      ocrFiles: [],
      ocrText: '',
      ocrLoading: false,
      disabled: false,
      onOcrFilesSelected,
      onOcrTextChange: vi.fn(),
      onRemoveOcrFile: vi.fn(),
    });
    const overlayEl = document.createElement('div');
    const popOverlay = pushOverlay(overlayEl);
    try {
      dragHandlers[0]({ payload: { type: 'drop', paths: ['/tmp/behind-modal.pdf'] } });
      expect(onOcrFilesSelected).not.toHaveBeenCalled();
    } finally {
      popOverlay();
    }

    // Once overlay closes, drops proceed normally.
    dragHandlers[0]({ payload: { type: 'drop', paths: ['/tmp/allowed.pdf'] } });
    expect(onOcrFilesSelected).toHaveBeenCalledWith(['/tmp/allowed.pdf']);
  });

  it('does not fire onOcrFilesSelected if component unmounts while OS file picker is open', async () => {
    let resolvePicker!: (v: string[] | null) => void;
    vi.mocked(open).mockImplementation(() => new Promise((res) => (resolvePicker = res)));
    const onOcrFilesSelected = vi.fn();

    const { unmount } = render(OcrDropZone, {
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
    unmount();

    resolvePicker(['/tmp/late.pdf']);
    await new Promise((r) => setTimeout(r, 0));
    expect(onOcrFilesSelected).not.toHaveBeenCalled();
  });
});
