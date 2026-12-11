// @vitest-environment jsdom
import { render, screen, fireEvent, waitFor, cleanup } from '@testing-library/svelte';
import { beforeEach, afterEach, describe, expect, it, vi } from 'vitest';
import OcrDropZone from './OcrDropZone.svelte';
import { open } from '@tauri-apps/plugin-dialog';

vi.mock('@tauri-apps/plugin-dialog', () => ({
  open: vi.fn(),
}));

vi.mock('@tauri-apps/api/webview', () => ({
  getCurrentWebview: () => ({
    onDragDropEvent: vi.fn(async () => () => {}),
  }),
}));

beforeEach(() => {
  vi.clearAllMocks();
});

afterEach(cleanup);

describe('OcrDropZone keyboard accessibility', () => {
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
});
