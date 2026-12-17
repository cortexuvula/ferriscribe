import { describe, it, expect, beforeEach, vi } from 'vitest';

// Mock the Tauri event + API modules. The event mock CAPTURES registered
// handlers so tests can fire them with realistic payload SHAPES — the
// previous inert mock (listen: vi.fn()) hid the chat-token payload bug
// where the backend's { content } object was concatenated as
// "[object Object]".
type CapturedHandler = (event: { event: string; payload: unknown }) => void;
const listeners = vi.hoisted(() => new Map<string, CapturedHandler[]>());
vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn((name: string, handler: CapturedHandler) => {
    if (!listeners.has(name)) listeners.set(name, []);
    listeners.get(name)!.push(handler);
    return Promise.resolve(() => {
      listeners.set(name, (listeners.get(name) || []).filter((h) => h !== handler));
    });
  }),
}));

/** Fire a captured listener the way Tauri would deliver it. */
function emit(name: string, payload: unknown) {
  for (const h of listeners.get(name) ?? []) h({ event: name, payload });
}
vi.mock('../api/ocr', () => ({
  ocrDocuments: vi.fn(),
}));
vi.mock('../api/chat', () => ({
  chatSend: vi.fn(),
  chatStream: vi.fn(),
  chatClearDocuments: vi.fn().mockResolvedValue(undefined),
  chatWithAgent: vi.fn(),
  listAiProviders: vi.fn(),
  setActiveProvider: vi.fn(),
  listModels: vi.fn(),
}));
vi.mock('../api/logging', () => ({
  log: { info: vi.fn(), warn: vi.fn(), error: vi.fn() },
}));
vi.mock('../api/invokeWithOfflineHandling', () => ({
  OfflineCancelled: class extends Error {},
  invokeWithOfflineHandling: vi.fn(),
}));
vi.mock('../types/errors', () => ({
  formatError: vi.fn((e: unknown) => String(e)),
}));

const { chat, isStreaming } = await import('./chat.svelte');

describe('ChatStore', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    listeners.clear();
    chat.cancel();
    chat.messages = [];
    chat.ocr.clearOcr();
  });

  it('starts with no messages', () => {
    expect(chat.messages).toHaveLength(0);
    expect(isStreaming.value).toBe(false);
  });

  it('addUserMessage adds a user-role message', () => {
    chat.addUserMessage('Hello');
    expect(chat.messages).toHaveLength(1);
    expect(chat.messages[0].role).toBe('user');
    expect(chat.messages[0].content).toBe('Hello');
    expect(chat.messages[0].id).toMatch(/^msg-/);
  });

  it('addAssistantMessage adds an assistant-role message', () => {
    chat.addAssistantMessage('Hi there', 'chat');
    expect(chat.messages).toHaveLength(1);
    expect(chat.messages[0].role).toBe('assistant');
    expect(chat.messages[0].agent).toBe('chat');
  });

  it('appendToLast appends to the last message content', () => {
    chat.addAssistantMessage('Hello');
    chat.appendToLast(' world');
    expect(chat.messages[0].content).toBe('Hello world');
  });

  it('appendToLast does nothing when messages is empty', () => {
    chat.appendToLast('test');
    expect(chat.messages).toHaveLength(0);
  });

  it('startStreaming adds an empty assistant message and sets streaming flag', () => {
    chat.startStreaming();
    expect(chat.messages).toHaveLength(1);
    expect(chat.messages[0].role).toBe('assistant');
    expect(chat.messages[0].content).toBe('');
    expect(isStreaming.value).toBe(true);
  });

  it('stopStreaming clears the streaming flag', () => {
    chat.startStreaming();
    chat.stopStreaming();
    expect(isStreaming.value).toBe(false);
  });

  it('cancel stops streaming and cleans up', () => {
    chat.startStreaming();
    chat.cancel();
    expect(isStreaming.value).toBe(false);
  });

  // ── sendMessage: the streaming engine (first real coverage) ────────────

  it('sendMessage streams tokens as text — never "[object Object]"', async () => {
    // chatStream resolves when we say so; meanwhile we fire events.
    let releaseStream: (() => void) | undefined;
    const { chatStream } = await import('../api/chat');
    vi.mocked(chatStream).mockImplementation(
      (_msgs, _opts) => new Promise<void>((res) => (releaseStream = res))
    );

    const sending = chat.sendMessage('summarize the lipid trend');
    // Listeners register before the stream call, so wait for the CALL.
    await vi.waitFor(() => expect(releaseStream).toBeInstanceOf(Function));

    // The store generated a stream id and handed it to chatStream; events
    // carry it back and stale-id events are discarded (stream filter).
    const streamId = vi.mocked(chatStream).mock.calls[0]?.[1]?.streamId;
    expect(streamId).toBeTruthy();

    // REALISTIC payloads: the backend emits TokenPayload objects with the
    // stream_id echoed.
    emit('chat-token', { stream_id: streamId, content: 'Lipids improved ' });
    emit('chat-token', { stream_id: streamId, content: 'since 2024.' });
    // A stale event from a previous stream must be ignored entirely.
    emit('chat-token', { stream_id: 'stale-stream', content: 'GARBAGE' });
    emit('chat-done', { stream_id: streamId, usage: null, finish_reason: 'stop' });
    releaseStream!();
    await sending;

    const last = chat.messages[chat.messages.length - 1];
    expect(last.role).toBe('assistant');
    expect(last.content).toBe('Lipids improved since 2024.');
    expect(last.content).not.toContain('[object Object]');
    expect(last.content).not.toContain('GARBAGE');
    expect(isStreaming.value).toBe(false);
  });

  it('sendMessage sends only user and non-empty assistant history', async () => {
    let captured: Array<{ role: string; content: string }> = [];
    const { chatStream } = await import('../api/chat');
    vi.mocked(chatStream).mockImplementation((msgs) => {
      captured = msgs;
      return Promise.resolve();
    });

    chat.addUserMessage('first question');
    chat.addAssistantMessage('first answer');
    await chat.sendMessage('second question');

    // The empty streaming placeholder is excluded; history is included.
    expect(captured.map((m) => m.content)).toEqual([
      'first question',
      'first answer',
      'second question',
    ]);
    expect(captured.every((m) => m.role === 'user' || m.role === 'assistant')).toBe(true);
  });

  it('sendMessage removes the placeholder on OfflineCancelled and stays silent', async () => {
    const { chatStream } = await import('../api/chat');
    const { OfflineCancelled } = await import('../api/invokeWithOfflineHandling');
    vi.mocked(chatStream).mockRejectedValue(new OfflineCancelled('cancel'));

    const before = chat.messages.length;
    await chat.sendMessage('hello');

    // User message only — no placeholder, no error text.
    expect(chat.messages.length).toBe(before + 1);
    expect(chat.messages[chat.messages.length - 1].content).toBe('hello');
    expect(isStreaming.value).toBe(false);
  });

  it('sendMessage surfaces stream errors into the assistant message', async () => {
    const { chatStream } = await import('../api/chat');
    vi.mocked(chatStream).mockRejectedValue(new Error('provider exploded'));

    await chat.sendMessage('hello');

    const last = chat.messages[chat.messages.length - 1];
    expect(last.role).toBe('assistant');
    expect(last.content).toContain('provider exploded');
    expect(isStreaming.value).toBe(false);
  });

  // ── Documents (drop → OCR → attached to the request) ───────────────────

  it('estimateTokens is a conservative chars/4 rounding up', async () => {
    const { estimateTokens, CHAT_DOC_BUDGET_TOKENS } = await import('./chat.svelte');
    expect(estimateTokens(0)).toBe(0);
    expect(estimateTokens(1)).toBe(1);
    expect(estimateTokens(80)).toBe(20);
    expect(CHAT_DOC_BUDGET_TOKENS).toBeGreaterThan(0);
  });

  it('done OCR files become documents and ride along with sendMessage', async () => {
    const { ocrDocuments } = await import('../api/ocr');
    vi.mocked(ocrDocuments).mockResolvedValue([
      { filename: 'consult.pdf', page_count: 3, text: 'Cardiology consult text' },
    ]);
    await chat.ocr.handleOcrFilesSelected(['/tmp/consult.pdf']);
    await new Promise((r) => setTimeout(r, 0));

    expect(chat.documents).toEqual([
      { id: expect.any(String), name: 'consult.pdf', content: 'Cardiology consult text' },
    ]);
    expect(chat.documentsTokenEstimate).toBeGreaterThan(0);

    let capturedDocs: Array<{ name: string; content: string }> | undefined;
    const { chatStream } = await import('../api/chat');
    vi.mocked(chatStream).mockImplementation((_msgs, opts) => {
      capturedDocs = opts?.documents;
      return Promise.resolve();
    });
    await chat.sendMessage('what does the consult say?');

    expect(capturedDocs).toEqual([
      { name: 'consult.pdf', content: 'Cardiology consult text' },
    ]);
  });

  it('no documents means no documents field on the request', async () => {
    const { chatStream } = await import('../api/chat');
    let capturedDocs: unknown = 'sentinel';
    vi.mocked(chatStream).mockImplementation((_msgs, opts) => {
      capturedDocs = opts?.documents;
      return Promise.resolve();
    });
    await chat.sendMessage('plain question');
    expect(capturedDocs).toBeUndefined();
  });

  it('clear() wipes documents along with the conversation', async () => {
    const { ocrDocuments } = await import('../api/ocr');
    vi.mocked(ocrDocuments).mockResolvedValue([
      { filename: 'labs.pdf', page_count: 1, text: 'LDL 3.2' },
    ]);
    await chat.ocr.handleOcrFilesSelected(['/tmp/labs.pdf']);
    await new Promise((r) => setTimeout(r, 0));
    expect(chat.documents.length).toBe(1);

    chat.clear();
    expect(chat.messages).toHaveLength(0);
    expect(chat.documents).toHaveLength(0);
    expect(chat.ocr.ocrFiles).toHaveLength(0);
  });

  it('chart-review mode flips when documents exceed the stuffing budget', async () => {
    const { CHAT_DOC_BUDGET_TOKENS } = await import('./chat.svelte');
    const { ocrDocuments } = await import('../api/ocr');
    vi.mocked(ocrDocuments).mockResolvedValue([
      // ~30k tokens of text — over the 24k budget.
      { filename: 'chart.pdf', page_count: 300, text: 'x'.repeat(CHAT_DOC_BUDGET_TOKENS * 4 + 100) },
    ]);
    await chat.ocr.handleOcrFilesSelected(['/tmp/chart.pdf']);
    await new Promise((r) => setTimeout(r, 0));

    expect(chat.chartReviewMode).toBe(true);
    expect(chat.documents).toHaveLength(1);
  });

  it('chart-review mode stays off within the budget', async () => {
    const { ocrDocuments } = await import('../api/ocr');
    vi.mocked(ocrDocuments).mockResolvedValue([
      { filename: 'note.pdf', page_count: 2, text: 'small note' },
    ]);
    await chat.ocr.handleOcrFilesSelected(['/tmp/note.pdf']);
    await new Promise((r) => setTimeout(r, 0));
    expect(chat.chartReviewMode).toBe(false);
  });

  // ── P1-39: async cancellation / superseding stream races ───────────────

  it('P1-39: cancelling during await listen() unregisters late handles and skips chatStream', async () => {
    const { listen } = await import('@tauri-apps/api/event');
    const { chatStream } = await import('../api/chat');
    const lateUnlisten = vi.fn();
    let resolveTokenListen!: (unlisten: () => void) => void;
    vi.mocked(listen).mockImplementationOnce(
      () =>
        new Promise<() => void>((res) => {
          resolveTokenListen = res;
        }),
    );

    const pending = chat.sendMessage('first question');
    // Cancel before the first `await listen(...)` resolves (e.g. tab unmount).
    chat.cancel();
    resolveTokenListen(lateUnlisten);
    await pending;

    expect(lateUnlisten).toHaveBeenCalledTimes(1);
    expect(chatStream).not.toHaveBeenCalled();
    expect(isStreaming.value).toBe(false);
  });

  it('P1-39: superseded stream OfflineCancelled rejection does not slice or kill newer active stream', async () => {
    const { chatStream } = await import('../api/chat');
    const { OfflineCancelled } = await import('../api/invokeWithOfflineHandling');
    let rejectFirst!: (err: unknown) => void;
    let resolveSecond!: () => void;
    vi.mocked(chatStream)
      .mockImplementationOnce(
        () =>
          new Promise<void>((_res, rej) => {
            rejectFirst = rej;
          }),
      )
      .mockImplementationOnce(
        () =>
          new Promise<void>((res) => {
            resolveSecond = res;
          }),
      );

    const first = chat.sendMessage('question 1');
    await vi.waitFor(() => expect(rejectFirst).toBeInstanceOf(Function));

    // User switches away (cancel) and returns to send question 2 before #1 rejects.
    chat.cancel();
    const second = chat.sendMessage('question 2');
    await vi.waitFor(() => expect(resolveSecond).toBeInstanceOf(Function));
    const streamId2 = vi.mocked(chatStream).mock.calls[1]?.[1]?.streamId;
    expect(streamId2).toBeTruthy();

    // Now stream #1 rejects with OfflineCancelled.
    rejectFirst(new OfflineCancelled('cancel'));
    await first;

    // Stream #2 must still be streaming with its assistant bubble intact.
    expect(isStreaming.value).toBe(true);
    expect(chat.messages[chat.messages.length - 1].role).toBe('assistant');

    // Stream #2 still receives tokens and completes cleanly.
    emit('chat-token', { stream_id: streamId2, content: 'Answer 2' });
    emit('chat-done', { stream_id: streamId2 });
    resolveSecond();
    await second;

    expect(chat.messages[chat.messages.length - 1].content).toBe('Answer 2');
    expect(isStreaming.value).toBe(false);
  });

  it('P1-39: superseded stream error rejection does not corrupt or tear down newer active stream', async () => {
    const { chatStream } = await import('../api/chat');
    let rejectFirst!: (err: unknown) => void;
    let resolveSecond!: () => void;
    vi.mocked(chatStream)
      .mockImplementationOnce(
        () =>
          new Promise<void>((_res, rej) => {
            rejectFirst = rej;
          }),
      )
      .mockImplementationOnce(
        () =>
          new Promise<void>((res) => {
            resolveSecond = res;
          }),
      );

    const first = chat.sendMessage('question 1');
    await vi.waitFor(() => expect(rejectFirst).toBeInstanceOf(Function));

    const second = chat.sendMessage('question 2');
    await vi.waitFor(() => expect(resolveSecond).toBeInstanceOf(Function));
    const streamId2 = vi.mocked(chatStream).mock.calls[1]?.[1]?.streamId;

    emit('chat-token', { stream_id: streamId2, content: 'Live reply ' });

    // Stale stream #1 fails late.
    rejectFirst(new Error('stale indexing error'));
    await first;

    // Stream #2's reply must NOT have stream #1's error appended, and listeners must survive.
    expect(isStreaming.value).toBe(true);
    expect(chat.messages[chat.messages.length - 1].content).toBe('Live reply ');

    emit('chat-token', { stream_id: streamId2, content: 'continues.' });
    emit('chat-done', { stream_id: streamId2 });
    resolveSecond();
    await second;

    expect(chat.messages[chat.messages.length - 1].content).toBe('Live reply continues.');
    expect(isStreaming.value).toBe(false);
  });
});
