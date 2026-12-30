// @vitest-environment jsdom
/**
 * ChatTab — tests for chat sending, keyboard/IME shortcuts, streaming Stop/Esc,
 * tab-switch survival, auto-scroll, document attachments, and "New chat" clear.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor } from '@testing-library/svelte';
import ChatTab from './ChatTab.svelte';
import { pushOverlay } from '../stores/overlay';

vi.mock('../api/chat', () => ({
  chatStream: vi.fn().mockResolvedValue(undefined),
  chatSend: vi.fn(),
  chatCancelStream: vi.fn().mockResolvedValue(undefined),
  chatWithAgent: vi.fn(),
  listAiProviders: vi.fn(),
  setActiveProvider: vi.fn(),
  listModels: vi.fn(),
  chatClearDocuments: vi.fn().mockResolvedValue(undefined),
}));
vi.mock('../api/ocr', () => ({
  ocrDocuments: vi.fn(),
  cancelOcrDocuments: vi.fn().mockResolvedValue(undefined),
}));
vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn().mockResolvedValue(() => {}),
}));
// OcrDropZone registers a native drag-drop listener on mount; jsdom has no
// Tauri window, so stub the webview API.
vi.mock('@tauri-apps/api/webview', () => ({
  getCurrentWebview: () => ({
    onDragDropEvent: vi.fn().mockResolvedValue(() => {}),
  }),
}));

const { chat, isStreaming, CHAT_DOC_MAX_BYTES } = await import('../stores/chat.svelte');
const { chatClearDocuments, chatStream, chatCancelStream } = await import('../api/chat');

beforeEach(() => {
  cleanup();
  chat.clear();
  vi.clearAllMocks();
});

afterEach(cleanup);

describe('ChatTab', () => {
  it('renders active chat-waiting copy and fallback, then clears it on the first token', async () => {
    const { listen } = await import('@tauri-apps/api/event');
    vi.mocked(chatStream).mockResolvedValue(undefined);
    await chat.sendMessage('Synthetic queued request');
    const streamId = vi.mocked(chatStream).mock.calls[0]?.[1]?.streamId;
    const waiting = vi.mocked(listen).mock.calls.find(([name]) => name === 'chat-waiting')![1];
    const token = vi.mocked(listen).mock.calls.find(([name]) => name === 'chat-token')![1];
    render(ChatTab);

    waiting({ event: 'chat-waiting', id: 1, payload: { stream_id: streamId, message: 'AI server busy (retry 1)' } });
    await waitFor(() => expect(screen.getByRole('status').textContent).toContain('AI server busy (retry 1)'));
    expect(screen.getByRole('button', { name: 'Stop' })).toBeTruthy();
    chat.waitingMessage = null;
    await screen.findByText('Waiting for local AI server…');

    token({ event: 'chat-token', id: 2, payload: { stream_id: streamId, content: 'Synthetic response' } });
    await waitFor(() => expect(screen.queryByText('Waiting for local AI server…')).toBeNull());
    expect(chat.waitingMessage).toBeNull();
    chat.cancel({ silent: true });
  });

  it('shows no clear control on an empty chat', () => {
    render(ChatTab);
    expect(screen.queryByRole('button', { name: 'New chat' })).toBeNull();
  });

  it('clears immediately (no confirm) when no documents are attached', async () => {
    chat.addUserMessage('hello');
    chat.addAssistantMessage('hi');
    render(ChatTab);

    const btn = screen.getByRole('button', { name: 'New chat' });
    await fireEvent.click(btn);

    expect(chat.messages).toHaveLength(0);
    expect(chatClearDocuments).toHaveBeenCalled();
  });

  it('confirms before clearing when documents are attached; cancel keeps them', async () => {
    const { ocrDocuments } = await import('../api/ocr');
    vi.mocked(ocrDocuments).mockResolvedValue([
      { filename: 'chart.pdf', page_count: 12, text: 'chart text' },
    ]);
    await chat.ocr.handleOcrFilesSelected(['/tmp/chart.pdf']);
    await new Promise((r) => setTimeout(r, 0));
    chat.addUserMessage('summarize');
    render(ChatTab);

    await fireEvent.click(screen.getByRole('button', { name: 'New chat' }));

    expect(screen.getByRole('button', { name: 'Clear chat' })).toBeTruthy();
    expect(chat.messages).toHaveLength(1);
    expect(chat.documents).toHaveLength(1);

    await fireEvent.click(screen.getByRole('button', { name: 'Keep' }));
    expect(chat.messages).toHaveLength(1);
    expect(chat.documents).toHaveLength(1);
    expect(chatClearDocuments).not.toHaveBeenCalled();
  });

  it('confirming the dialog wipes messages and documents', async () => {
    const { ocrDocuments } = await import('../api/ocr');
    vi.mocked(ocrDocuments).mockResolvedValue([
      { filename: 'chart.pdf', page_count: 12, text: 'chart text' },
    ]);
    await chat.ocr.handleOcrFilesSelected(['/tmp/chart.pdf']);
    await new Promise((r) => setTimeout(r, 0));
    chat.addUserMessage('summarize');
    render(ChatTab);

    await fireEvent.click(screen.getByRole('button', { name: 'New chat' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Clear chat' }));

    expect(chat.messages).toHaveLength(0);
    expect(chat.documents).toHaveLength(0);
    expect(chat.ocr.ocrFiles).toHaveLength(0);
    expect(chatClearDocuments).toHaveBeenCalled();
  });

  it('P1-38: renders duplicate filenames across drops without crashing with each_key_duplicate', async () => {
    const { ocrDocuments } = await import('../api/ocr');
    vi.mocked(ocrDocuments).mockResolvedValue([
      { filename: 'labs.pdf', page_count: 1, text: 'CBC normal' },
    ]);

    await chat.ocr.handleOcrFilesSelected(['/dirA/labs.pdf']);
    await chat.ocr.handleOcrFilesSelected(['/dirB/labs.pdf']);
    await new Promise((r) => setTimeout(r, 0));

    expect(chat.documents).toHaveLength(2);
    expect(chat.documents[0].id).not.toBe(chat.documents[1].id);

    const { container } = render(ChatTab);
    const lines = container.querySelectorAll('.doc-line');
    expect(lines).toHaveLength(2);
    expect(lines[0].textContent).toContain('labs.pdf');
    expect(lines[1].textContent).toContain('labs.pdf');
  });

  it('sends on Enter, allows newline on Shift+Enter, and ignores IME composing Enter (M12)', async () => {
    const sendSpy = vi.spyOn(chat, 'sendMessage').mockResolvedValue(undefined);
    render(ChatTab);

    const textarea = screen.getByLabelText('Chat message') as HTMLTextAreaElement;
    await fireEvent.input(textarea, { target: { value: '中文' } });

    // IME composing Enter must NOT submit
    await fireEvent.keyDown(textarea, { key: 'Enter', isComposing: true });
    expect(sendSpy).not.toHaveBeenCalled();

    // Shift+Enter must NOT submit
    await fireEvent.keyDown(textarea, { key: 'Enter', shiftKey: true });
    expect(sendSpy).not.toHaveBeenCalled();

    // Plain Enter submits and clears input
    await fireEvent.keyDown(textarea, { key: 'Enter' });
    expect(sendSpy).toHaveBeenCalledWith('中文');
    expect(textarea.value).toBe('');
    sendSpy.mockRestore();
  });

  it('Imp #3: shows Stop button during streaming, keeps textarea editable, and cancels on Stop / Escape', async () => {
    vi.mocked(chatStream).mockImplementation(() => new Promise<void>(() => {}));
    render(ChatTab);

    const textarea = screen.getByLabelText('Chat message') as HTMLTextAreaElement;
    await fireEvent.input(textarea, { target: { value: 'hello' } });
    await fireEvent.click(screen.getByRole('button', { name: 'Send' }));

    await waitFor(() => expect(isStreaming.value).toBe(true));

    // Textarea remains editable so user can draft follow-up without losing focus
    expect(textarea.disabled).toBe(false);
    const stopBtn = screen.getByRole('button', { name: 'Stop' });
    expect(stopBtn).toBeTruthy();

    await fireEvent.click(stopBtn);
    expect(isStreaming.value).toBe(false);
    expect(chatCancelStream).toHaveBeenCalledTimes(1);

    // Start again and cancel via Escape
    await fireEvent.input(textarea, { target: { value: 'second' } });
    await fireEvent.click(screen.getByRole('button', { name: 'Send' }));
    await waitFor(() => expect(isStreaming.value).toBe(true));

    await fireEvent.keyDown(window, { key: 'Escape' });
    expect(isStreaming.value).toBe(false);
  });

  it('M11: unmounting ChatTab (tab switch) does NOT cancel an active singleton stream', async () => {
    vi.mocked(chatStream).mockImplementation(() => new Promise<void>(() => {}));
    const { unmount } = render(ChatTab);

    const textarea = screen.getByLabelText('Chat message');
    await fireEvent.input(textarea, { target: { value: 'keep running' } });
    await fireEvent.click(screen.getByRole('button', { name: 'Send' }));
    await waitFor(() => expect(isStreaming.value).toBe(true));

    unmount();

    expect(isStreaming.value).toBe(true);
    expect(chatCancelStream).not.toHaveBeenCalled();
  });

  it('M15: disables Send while OCR is loading and requires confirmation to clear in-progress OCR', async () => {
    const { ocrDocuments } = await import('../api/ocr');
    let resolveOcr!: (v: Array<{ filename: string; text: string; page_count: number }>) => void;
    vi.mocked(ocrDocuments).mockImplementation(() => new Promise((res) => (resolveOcr = res)));

    render(ChatTab);
    void chat.ocr.handleOcrFilesSelected(['/tmp/big-chart.pdf']);

    await waitFor(() => expect(chat.ocr.ocrLoading).toBe(true));

    const textarea = screen.getByLabelText('Chat message');
    await fireEvent.input(textarea, { target: { value: 'Summarize this' } });

    const sendBtn = screen.getByRole('button', { name: 'Extracting…' }) as HTMLButtonElement;
    expect(sendBtn.disabled).toBe(true);

    // Header "New chat" is visible for in-progress OCR and prompts ConfirmDialog
    await fireEvent.click(screen.getByRole('button', { name: 'New chat' }));
    expect(screen.getByRole('button', { name: 'Clear chat' })).toBeTruthy();

    resolveOcr([{ filename: 'big-chart.pdf', text: 'Done', page_count: 10 }]);
  });

  it('M8 & L7 & L9: shows rounded per-doc token counts, BM25 hint, and blocks Send over 5 MB limit', async () => {
    const { ocrDocuments } = await import('../api/ocr');
    vi.mocked(ocrDocuments).mockResolvedValueOnce([
      { filename: 'small.pdf', page_count: 1, text: 'a'.repeat(101) },
    ]);
    await chat.ocr.handleOcrFilesSelected(['/tmp/small.pdf']);
    await new Promise((r) => setTimeout(r, 0));

    const { container } = render(ChatTab);
    // 101 chars -> Math.ceil(101 / 4) = 26 (never 25.25)
    expect(container.querySelector('.doc-line')?.textContent).toContain('~26 tokens');
    expect(container.querySelector('.doc-line')?.textContent).not.toContain('25.25');

    // Oversized > 5 MB triggers .over-budget class, alert, and disables Send
    chat.ocr.clearOcr();
    vi.mocked(ocrDocuments).mockResolvedValueOnce([
      { filename: 'huge.pdf', page_count: 500, text: 'x'.repeat(CHAT_DOC_MAX_BYTES + 100) },
    ]);
    await chat.ocr.handleOcrFilesSelected(['/tmp/huge.pdf']);
    await new Promise((r) => setTimeout(r, 0));

    await waitFor(() => {
      expect(container.querySelector('.doc-summary.over-budget')).not.toBeNull();
      expect(screen.getByRole('alert').textContent).toContain('5 MB');
    });

    const textarea = screen.getByLabelText('Chat message');
    await fireEvent.input(textarea, { target: { value: 'ask' } });
    const sendBtn = screen.getByRole('button', { name: 'Send' }) as HTMLButtonElement;
    expect(sendBtn.disabled).toBe(true);
  });

  it('H3: clicking remove on a document chip calls chat.removeDocument -> chatClearDocuments', async () => {
    const { ocrDocuments } = await import('../api/ocr');
    vi.mocked(ocrDocuments).mockResolvedValue([
      { filename: 'labs.pdf', page_count: 1, text: 'CBC normal' },
    ]);
    await chat.ocr.handleOcrFilesSelected(['/tmp/labs.pdf']);
    await new Promise((r) => setTimeout(r, 0));

    render(ChatTab);
    await fireEvent.click(screen.getByRole('button', { name: 'Remove labs.pdf' }));

    expect(chat.documents).toHaveLength(0);
    expect(chatClearDocuments).toHaveBeenCalledTimes(1);
  });

  it('M13: auto-scrolls when near bottom and respects user scrolling up, resetting on send', async () => {
    const { container } = render(ChatTab);
    const messagesArea = container.querySelector('.messages-area') as HTMLDivElement;

    // Mock scroll geometry: scrollable height 1000, viewport 400
    let scrollTopVal = 0;
    Object.defineProperty(messagesArea, 'scrollHeight', { value: 1000, configurable: true });
    Object.defineProperty(messagesArea, 'clientHeight', { value: 400, configurable: true });
    Object.defineProperty(messagesArea, 'scrollTop', {
      get: () => scrollTopVal,
      set: (v: number) => {
        scrollTopVal = v;
      },
      configurable: true,
    });

    // User scrolls up (1000 - 100 - 400 = 500 >= 100 -> userNearBottom = false)
    scrollTopVal = 100;
    await fireEvent.scroll(messagesArea);

    // Incoming message while scrolled up must NOT yank scrollTop to 1000
    chat.addAssistantMessage('Incoming message while reading history');
    await new Promise((r) => setTimeout(r, 30));
    expect(scrollTopVal).toBe(100);

    // Explicitly sending a message resets userNearBottom = true and scrolls to bottom
    const sendSpy = vi.spyOn(chat, 'sendMessage').mockImplementation(async (t) => {
      chat.addUserMessage(t);
    });
    const textarea = screen.getByLabelText('Chat message');
    await fireEvent.input(textarea, { target: { value: 'New question' } });
    await fireEvent.click(screen.getByRole('button', { name: 'Send' }));
    await waitFor(() => expect(scrollTopVal).toBe(1000));
    sendSpy.mockRestore();
  });

  it('Imp #5: messages area has role="log" and aria-busy reflects streaming', () => {
    render(ChatTab);
    const log = screen.getByRole('log', { name: 'Chat messages' });
    expect(log.getAttribute('aria-busy')).toBe('false');
  });

  it('Escape stands down when any modal/overlay is open via pushOverlay', async () => {
    vi.mocked(chatStream).mockImplementation(() => new Promise<void>(() => {}));
    render(ChatTab);

    const textarea = screen.getByLabelText('Chat message');
    await fireEvent.input(textarea, { target: { value: 'Stream while modal opens' } });
    await fireEvent.click(screen.getByRole('button', { name: 'Send' }));
    await waitFor(() => expect(isStreaming.value).toBe(true));

    const overlayEl = document.createElement('div');
    const popOverlay = pushOverlay(overlayEl);
    try {
      await fireEvent.keyDown(window, { key: 'Escape' });
      await fireEvent.keyDown(textarea, { key: 'Escape' });
      expect(isStreaming.value).toBe(true);
      expect(chatCancelStream).not.toHaveBeenCalled();
    } finally {
      popOverlay();
    }

    // Once the overlay closes, Escape cancels the stream cleanly.
    await fireEvent.keyDown(window, { key: 'Escape' });
    expect(isStreaming.value).toBe(false);
    expect(chatCancelStream).toHaveBeenCalledTimes(1);
  });

  it('IME Escape (isComposing / keyCode 229) does not cancel an active stream', async () => {
    vi.mocked(chatStream).mockImplementation(() => new Promise<void>(() => {}));
    render(ChatTab);

    const textarea = screen.getByLabelText('Chat message');
    await fireEvent.input(textarea, { target: { value: 'Stream while IME active' } });
    await fireEvent.click(screen.getByRole('button', { name: 'Send' }));
    await waitFor(() => expect(isStreaming.value).toBe(true));

    // IME composing Escape on textarea bubbles to window — must NOT cancel stream.
    await fireEvent.keyDown(textarea, { key: 'Escape', isComposing: true });
    await fireEvent.keyDown(window, { key: 'Escape', keyCode: 229 });
    expect(isStreaming.value).toBe(true);
    expect(chatCancelStream).not.toHaveBeenCalled();

    // Non-composing Escape cancels cleanly.
    await fireEvent.keyDown(window, { key: 'Escape' });
    expect(isStreaming.value).toBe(false);
    expect(chatCancelStream).toHaveBeenCalledTimes(1);
  });

  it('disables OcrDropZone while streaming and renders indexing progress counts', async () => {
    vi.mocked(chatStream).mockImplementation(() => new Promise<void>(() => {}));
    render(ChatTab);

    const textarea = screen.getByLabelText('Chat message');
    await fireEvent.input(textarea, { target: { value: 'Index my chart' } });
    await fireEvent.click(screen.getByRole('button', { name: 'Send' }));
    await waitFor(() => expect(isStreaming.value).toBe(true));

    const dropzone = screen.getByRole('button', { name: /Drop documents here/ });
    expect(dropzone.getAttribute('aria-disabled')).toBe('true');

    chat.streamStatus = 'indexing';
    chat.indexingProgress = { done: 7, total: 20 };
    await waitFor(() => {
      expect(screen.getByText('Indexing chart (7/20)…')).toBeTruthy();
    });
  });
});
