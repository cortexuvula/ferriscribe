import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';

// Mock the Tauri event + API modules. The event mock CAPTURES registered
// handlers so tests can fire them with realistic payload SHAPES.
type CapturedHandler = (event: { event: string; payload: unknown }) => void;
const listeners = vi.hoisted(() => new Map<string, CapturedHandler[]>());
vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn((name: string, handler: CapturedHandler) => {
    if (!listeners.has(name)) listeners.set(name, []);
    listeners.get(name)!.push(handler);
    return Promise.resolve(() => {
      listeners.set(
        name,
        (listeners.get(name) || []).filter((h) => h !== handler),
      );
    });
  }),
}));

/** Fire a captured listener the way Tauri would deliver it. */
function emit(name: string, payload: unknown) {
  for (const h of listeners.get(name) ?? []) h({ event: name, payload });
}
vi.mock('../api/ocr', () => ({
  ocrDocuments: vi.fn(),
  cancelOcrDocuments: vi.fn().mockResolvedValue(undefined),
}));
vi.mock('../api/chat', () => ({
  chatSend: vi.fn(),
  chatStream: vi.fn(),
  chatCancelStream: vi.fn().mockResolvedValue(undefined),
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
  formatError: vi.fn((e: unknown) =>
    e && typeof e === 'object' && 'message' in e
      ? String((e as { message: unknown }).message)
      : String(e),
  ),
}));

const {
  chat,
  isStreaming,
  estimateTokens,
  utf8ByteLength,
  CHAT_DOC_BUDGET_TOKENS,
  CHAT_DOC_STUFFING_BYTES,
  CHAT_DOC_MAX_BYTES,
  CHAT_HISTORY_MAX_BYTES,
  trimApiMessages,
  parseEditedDocuments,
} = await import('./chat.svelte');

describe('ChatStore', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    listeners.clear();
    chat.cancel({ silent: true });
    chat.messages = [];
    chat.ocr.clearOcr();
    chat.bm25OnlyMode = false;
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('starts with no messages', () => {
    expect(chat.messages).toHaveLength(0);
    expect(isStreaming.value).toBe(false);
    expect(chat.isStreaming).toBe(false);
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

  it('appendToLast appends in place to the last message content', () => {
    chat.addAssistantMessage('Hello');
    chat.appendToLast(' world');
    expect(chat.messages[0].content).toBe('Hello world');
  });

  it('appendToLast does nothing when messages is empty', () => {
    chat.appendToLast('test');
    expect(chat.messages).toHaveLength(0);
  });

  it('L1: appendOrOverwriteLast strips leading newlines on empty placeholder and separates with \\n\\n on non-empty', () => {
    chat.startStreaming();
    chat.appendOrOverwriteLast('\n\nError: boom');
    expect(chat.messages[0].content).toBe('Error: boom');

    chat.appendOrOverwriteLast('\n\n(Stream timed out)');
    expect(chat.messages[0].content).toBe('Error: boom\n\n(Stream timed out)');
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

  // ── sendMessage: streaming engine & event contracts ────────────────────

  it('scopes chat-waiting, resets the watchdog beyond five minutes, and clears waiting on first token', async () => {
    vi.useFakeTimers();
    const { chatStream, chatCancelStream } = await import('../api/chat');
    vi.mocked(chatStream).mockResolvedValue(undefined);
    await chat.sendMessage('Synthetic queued request');
    const streamId = vi.mocked(chatStream).mock.calls[0]?.[1]?.streamId;

    vi.advanceTimersByTime(4 * 60 * 1000);
    emit('chat-waiting', { stream_id: 'stale', message: 'Ignore this wait' });
    expect(chat.streamStatus).toBe('thinking');
    expect(chat.waitingMessage).toBeNull();

    emit('chat-waiting', { stream_id: streamId, message: 'Waiting for local AI server…' });
    expect(chat.streamStatus).toBe('waiting');
    expect(chat.waitingMessage).toBe('Waiting for local AI server…');
    vi.advanceTimersByTime(4 * 60 * 1000);
    emit('chat-waiting', { stream_id: streamId, message: 'AI server busy (retry 2)' });
    vi.advanceTimersByTime(4 * 60 * 1000);
    expect(chat.isStreaming).toBe(true);
    expect(chatCancelStream).not.toHaveBeenCalled();
    expect(chat.waitingMessage).toBe('AI server busy (retry 2)');

    emit('chat-token', { stream_id: streamId, content: 'Synthetic response' });
    expect(chat.waitingMessage).toBeNull();
    expect(chat.streamStatus).toBe('streaming');
    emit('chat-done', { stream_id: streamId });
    expect(listeners.get('chat-waiting')).toHaveLength(0);
  });

  it.each(['chat-thinking', 'chat-reset', 'chat-done', 'chat-error', 'cancel', 'clear'])(
    'clears waiting state on %s',
    async (event) => {
      const { chatStream } = await import('../api/chat');
      vi.mocked(chatStream).mockResolvedValue(undefined);
      await chat.sendMessage('Synthetic request');
      const streamId = vi.mocked(chatStream).mock.calls[0]?.[1]?.streamId;
      emit('chat-waiting', { stream_id: streamId, message: 'Waiting for local AI server…' });
      expect(chat.waitingMessage).not.toBeNull();

      if (event === 'cancel') chat.cancel();
      else if (event === 'clear') chat.clear();
      else emit(event, { stream_id: streamId, chars: 1, message: 'Synthetic failure' });

      expect(chat.waitingMessage).toBeNull();
      expect(chat.streamStatus).not.toBe('waiting');
      chat.cancel({ silent: true });
      expect(listeners.get('chat-waiting')).toHaveLength(0);
    },
  );

  it('ignores stale wait heartbeats without extending the active watchdog', async () => {
    vi.useFakeTimers();
    const { chatStream, chatCancelStream } = await import('../api/chat');
    vi.mocked(chatStream).mockResolvedValue(undefined);
    await chat.sendMessage('Synthetic request');
    const streamId = vi.mocked(chatStream).mock.calls[0]?.[1]?.streamId;
    vi.advanceTimersByTime(4 * 60 * 1000);
    emit('chat-waiting', { stream_id: 'stale', message: 'Ignore this wait' });
    vi.advanceTimersByTime(60 * 1000);
    expect(chat.isStreaming).toBe(false);
    expect(chatCancelStream).toHaveBeenCalledWith(streamId);
    expect(chat.waitingMessage).toBeNull();
  });

  it('sendMessage streams tokens as text and NEVER calls chatCancelStream on normal chat-done (H4)', async () => {
    let releaseStream: (() => void) | undefined;
    const { chatStream, chatCancelStream } = await import('../api/chat');
    vi.mocked(chatStream).mockImplementation(
      (_msgs, _opts) => new Promise<void>((res) => (releaseStream = res)),
    );

    const sending = chat.sendMessage('summarize the lipid trend');
    await vi.waitFor(() => expect(releaseStream).toBeInstanceOf(Function));

    const streamId = vi.mocked(chatStream).mock.calls[0]?.[1]?.streamId;
    expect(streamId).toBeTruthy();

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
    expect(last.truncated).toBeUndefined();
    expect(isStreaming.value).toBe(false);
    expect(chatCancelStream).not.toHaveBeenCalled();
  });

  it('explicit cancel() sends chatCancelStream with streamId, pops empty placeholder, or annotates partial reply (H4 & M11)', async () => {
    const { chatStream, chatCancelStream } = await import('../api/chat');
    let release1!: () => void;
    let release2!: () => void;
    vi.mocked(chatStream)
      .mockImplementationOnce(() => new Promise<void>((res) => (release1 = res)))
      .mockImplementationOnce(() => new Promise<void>((res) => (release2 = res)));

    // Case 1: cancel before first token -> pops empty assistant placeholder
    const s1 = chat.sendMessage('empty cancel test');
    await vi.waitFor(() => expect(release1).toBeInstanceOf(Function));
    const sid1 = vi.mocked(chatStream).mock.calls[0]?.[1]?.streamId;
    chat.cancel();
    release1();
    await s1;

    expect(chatCancelStream).toHaveBeenCalledWith(sid1);
    expect(chat.messages).toHaveLength(1);
    expect(chat.messages[0].role).toBe('user');

    // Case 2: cancel after partial tokens -> appends (Cancelled)
    const s2 = chat.sendMessage('partial cancel test');
    await vi.waitFor(() => expect(release2).toBeInstanceOf(Function));
    const sid2 = vi.mocked(chatStream).mock.calls[1]?.[1]?.streamId;
    emit('chat-token', { stream_id: sid2, content: 'Partial reply' });
    chat.cancel();
    release2();
    await s2;

    expect(chatCancelStream).toHaveBeenCalledWith(sid2);
    const last = chat.messages[chat.messages.length - 1];
    expect(last.role).toBe('assistant');
    expect(last.content).toBe('Partial reply\n\n(Cancelled)');
  });

  it('H5, H6, Imp #15: handles chat-thinking, chat-indexing, and chat-retrieval-mode events and resets timeout', async () => {
    vi.useFakeTimers();
    const { chatStream, chatCancelStream } = await import('../api/chat');
    let release!: () => void;
    vi.mocked(chatStream).mockImplementation(() => new Promise<void>((res) => (release = res)));

    const sending = chat.sendMessage('review chart');
    await vi.waitFor(() => expect(release).toBeInstanceOf(Function));
    const streamId = vi.mocked(chatStream).mock.calls[0]?.[1]?.streamId;

    // Advance 4 min, receive chat-indexing -> resets 5 min timer
    vi.advanceTimersByTime(4 * 60 * 1000);
    emit('chat-indexing', { stream_id: streamId, done: 12, total: 50 });
    expect(chat.streamStatus).toBe('indexing');
    expect(chat.indexingProgress).toEqual({ done: 12, total: 50 });

    // Advance another 4 min (8 min total > 5 min), receive chat-thinking -> still alive!
    vi.advanceTimersByTime(4 * 60 * 1000);
    emit('chat-thinking', { stream_id: streamId, chars: 320 });
    expect(chat.streamStatus).toBe('thinking');
    expect(isStreaming.value).toBe(true);
    expect(chatCancelStream).not.toHaveBeenCalled();

    // Receive retrieval-mode bm25_only
    emit('chat-retrieval-mode', { stream_id: streamId, mode: 'retrieval', bm25_only: true });
    expect(chat.bm25OnlyMode).toBe(true);

    // Stale retrieval-mode event must be ignored
    emit('chat-retrieval-mode', { stream_id: 'other', mode: 'stuffing', bm25_only: false });
    expect(chat.bm25OnlyMode).toBe(true);

    // Token arrives -> switches to streaming and clears indexingProgress
    emit('chat-token', { stream_id: streamId, content: 'Done.' });
    expect(chat.streamStatus).toBe('streaming');
    expect(chat.indexingProgress).toBeNull();

    emit('chat-done', { stream_id: streamId, finish_reason: 'stop' });
    release();
    await sending;

    expect(chat.streamStatus).toBe('idle');
    expect(isStreaming.value).toBe(false);
    expect(chatCancelStream).not.toHaveBeenCalled();
  });

  it('Imp #4: marks assistant message truncated on finish_reason === "length" and flags empty completions', async () => {
    const { chatStream } = await import('../api/chat');
    vi.mocked(chatStream).mockResolvedValue(undefined);

    // Truncated reply
    await chat.sendMessage('long question');
    const sid1 = vi.mocked(chatStream).mock.calls[0]?.[1]?.streamId;
    emit('chat-token', { stream_id: sid1, content: 'Cut off text' });
    emit('chat-done', { stream_id: sid1, finish_reason: 'length' });

    expect(chat.messages[chat.messages.length - 1].truncated).toBe(true);
    expect(chat.messages[chat.messages.length - 1].content).toBe('Cut off text');

    // Empty non-cancelled completion
    await chat.sendMessage('empty reply question');
    const sid2 = vi.mocked(chatStream).mock.calls[1]?.[1]?.streamId;
    emit('chat-done', { stream_id: sid2, finish_reason: 'stop' });

    expect(chat.messages[chat.messages.length - 1].content).toContain('No response generated');
  });

  it('backend-initiated finish_reason === "cancelled" pops empty placeholder or marks partial reply', async () => {
    const { chatStream, chatCancelStream } = await import('../api/chat');
    vi.mocked(chatStream).mockResolvedValue(undefined);

    // 1. Empty placeholder popped on backend cancel (e.g. removeDocument -> chat_clear_documents)
    await chat.sendMessage('cancelled before first token');
    const sid1 = vi.mocked(chatStream).mock.calls[0]?.[1]?.streamId;
    expect(chat.messages).toHaveLength(2);
    emit('chat-done', { stream_id: sid1, finish_reason: 'cancelled' });

    expect(isStreaming.value).toBe(false);
    expect(chat.messages).toHaveLength(1);
    expect(chat.messages[0].role).toBe('user');
    expect(chatCancelStream).not.toHaveBeenCalled();

    // 2. Partial reply annotated with (Cancelled)
    await chat.sendMessage('cancelled mid-stream');
    const sid2 = vi.mocked(chatStream).mock.calls[1]?.[1]?.streamId;
    emit('chat-token', { stream_id: sid2, content: 'Partial answer' });
    emit('chat-done', { stream_id: sid2, finish_reason: 'cancelled' });

    expect(isStreaming.value).toBe(false);
    expect(chat.messages[chat.messages.length - 1].content).toBe('Partial answer\n\n(Cancelled)');
    expect(chatCancelStream).not.toHaveBeenCalled();
  });

  it('handles chat-error events (filtering stale stream_ids) without firing chatCancelStream', async () => {
    const { chatStream, chatCancelStream } = await import('../api/chat');
    vi.mocked(chatStream).mockResolvedValue(undefined);

    await chat.sendMessage('will fail');
    const sid = vi.mocked(chatStream).mock.calls[0]?.[1]?.streamId;

    // Stale error ignored
    emit('chat-error', { stream_id: 'stale-id', message: 'ignore me' });
    expect(isStreaming.value).toBe(true);

    // Active stream error surfaced cleanly with no leading blank lines
    emit('chat-error', { stream_id: sid, message: 'backend exploded' });
    expect(isStreaming.value).toBe(false);
    expect(chat.messages[chat.messages.length - 1].content).toBe('Error: backend exploded');
    expect(chatCancelStream).not.toHaveBeenCalled();
  });

  it('5-minute safety timeout appends timeout notice, calls chatCancelStream, and aborts offline signal', async () => {
    vi.useFakeTimers();
    const { chatStream, chatCancelStream } = await import('../api/chat');
    let capturedSignal: AbortSignal | undefined;
    vi.mocked(chatStream).mockImplementation((_msgs, opts) => {
      capturedSignal = opts?.signal;
      return new Promise<void>(() => {});
    });

    void chat.sendMessage('hangs forever');
    await vi.waitFor(() => expect(capturedSignal).toBeDefined());
    const sid = vi.mocked(chatStream).mock.calls[0]?.[1]?.streamId;

    vi.advanceTimersByTime(5 * 60 * 1000);

    expect(isStreaming.value).toBe(false);
    expect(chat.messages[chat.messages.length - 1].content).toBe(
      '(Stream timed out — no response received)',
    );
    expect(chatCancelStream).toHaveBeenCalledWith(sid);
    expect(capturedSignal?.aborted).toBe(true);
  });

  it('M9: pauses safety timeout during EndpointOfflineDialog wait and resumes after', async () => {
    vi.useFakeTimers();
    const { chatStream, chatCancelStream } = await import('../api/chat');
    let capturedOpts: Parameters<typeof chatStream>[1];
    let release!: () => void;
    vi.mocked(chatStream).mockImplementation((_msgs, opts) => {
      capturedOpts = opts;
      return new Promise<void>((res) => (release = res));
    });

    const sending = chat.sendMessage('offline wait');
    await vi.waitFor(() => expect(capturedOpts).toBeDefined());

    // Enter offline dialog wait -> timeout pauses
    capturedOpts?.onOfflineWaitStart?.();
    vi.advanceTimersByTime(10 * 60 * 1000); // 10 minutes while user is away
    expect(isStreaming.value).toBe(true);
    expect(chatCancelStream).not.toHaveBeenCalled();

    // User clicks retry -> timeout resumes
    capturedOpts?.onOfflineWaitEnd?.();
    vi.advanceTimersByTime(5 * 60 * 1000);
    expect(isStreaming.value).toBe(false);
    expect(chatCancelStream).toHaveBeenCalledTimes(1);

    release();
    await sending;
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

    expect(captured.map((m) => m.content)).toEqual([
      'first question',
      'first answer',
      'second question',
    ]);
    expect(captured.every((m) => m.role === 'user' || m.role === 'assistant')).toBe(true);
  });

  it('M14: trimApiMessages applies newest-first <=195k byte sliding window and never starts with assistant', () => {
    const big = 'a'.repeat(80_000);
    const history = [
      { role: 'user', content: `old-user-${big}` },
      { role: 'assistant', content: `old-asst-${big}` },
      { role: 'user', content: `mid-user-${big}` },
      { role: 'assistant', content: 'short-asst' },
      { role: 'user', content: 'latest-question' },
    ];
    const trimmed = trimApiMessages(history, CHAT_HISTORY_MAX_BYTES);
    expect(trimmed[0].role).toBe('user');
    expect(trimmed[trimmed.length - 1].content).toBe('latest-question');
    const totalBytes = trimmed.reduce((n, m) => n + new TextEncoder().encode(m.content).length, 0);
    expect(totalBytes).toBeLessThanOrEqual(CHAT_HISTORY_MAX_BYTES);
    expect(trimmed.map((m) => m.content)).toEqual([
      `mid-user-${big}`,
      'short-asst',
      'latest-question',
    ]);
  });

  it('M14: sendMessage trims IPC history >200k bytes while preserving full UI scrollback', async () => {
    const { chatStream } = await import('../api/chat');
    let captured: Array<{ role: string; content: string }> = [];
    vi.mocked(chatStream).mockImplementation((msgs) => {
      captured = msgs;
      return Promise.resolve();
    });

    const chunk = 'x'.repeat(70_000);
    chat.addUserMessage(`u1-${chunk}`);
    chat.addAssistantMessage(`a1-${chunk}`);
    chat.addUserMessage(`u2-${chunk}`);
    chat.addAssistantMessage(`a2-${chunk}`);
    await chat.sendMessage('latest');

    // UI keeps all 5 + streaming placeholder = 6 messages
    expect(chat.messages).toHaveLength(6);
    // IPC payload stays <= 195k bytes and starts with user
    expect(captured[0].role).toBe('user');
    expect(captured[captured.length - 1].content).toBe('latest');
    const sentBytes = captured.reduce((n, m) => n + new TextEncoder().encode(m.content).length, 0);
    expect(sentBytes).toBeLessThanOrEqual(CHAT_HISTORY_MAX_BYTES);
  });

  it('sendMessage removes the placeholder on OfflineCancelled and stays silent', async () => {
    const { chatStream } = await import('../api/chat');
    const { OfflineCancelled } = await import('../api/invokeWithOfflineHandling');
    vi.mocked(chatStream).mockRejectedValue(new OfflineCancelled('cancel'));

    const before = chat.messages.length;
    await chat.sendMessage('hello');

    expect(chat.messages.length).toBe(before + 1);
    expect(chat.messages[chat.messages.length - 1].content).toBe('hello');
    expect(isStreaming.value).toBe(false);
  });

  it('sendMessage surfaces stream errors into the assistant message without leading blank lines', async () => {
    const { chatStream } = await import('../api/chat');
    vi.mocked(chatStream).mockRejectedValue(new Error('provider exploded'));

    await chat.sendMessage('hello');

    const last = chat.messages[chat.messages.length - 1];
    expect(last.role).toBe('assistant');
    expect(last.content).toBe('Error: provider exploded');
    expect(isStreaming.value).toBe(false);
  });

  // ── Documents (drop → OCR → editable preview → attached to request) ────

  it('estimateTokens is a conservative chars/4 rounding up', () => {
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

    expect(capturedDocs).toEqual([{ name: 'consult.pdf', content: 'Cardiology consult text' }]);
  });

  it('H1: manual edits in ocrTextOverride propagate to chat.documents and chatStream (single & multi-file)', async () => {
    const { ocrDocuments } = await import('../api/ocr');
    const { chatStream } = await import('../api/chat');
    let capturedDocs: Array<{ name: string; content: string }> | undefined;
    vi.mocked(chatStream).mockImplementation((_msgs, opts) => {
      capturedDocs = opts?.documents;
      return Promise.resolve();
    });

    // Single file dosage correction & PHI redaction
    vi.mocked(ocrDocuments).mockResolvedValueOnce([
      { filename: 'rx.pdf', page_count: 1, text: 'John Doe - Metformin 1000 mg' },
    ]);
    await chat.ocr.handleOcrFilesSelected(['/tmp/rx.pdf']);
    await new Promise((r) => setTimeout(r, 0));

    chat.ocr.handleOcrTextChange('--- rx.pdf ---\n[REDACTED] - Metformin 500 mg');
    await chat.sendMessage('check dose');
    expect(capturedDocs).toEqual([{ name: 'rx.pdf', content: '[REDACTED] - Metformin 500 mg' }]);

    // Multi-file edited preview parsed back into per-file documents
    const multi = parseEditedDocuments('--- a.pdf ---\nEdited A\n\n--- b.pdf ---\nEdited B', [
      { id: 'id-a', filename: 'a.pdf' },
      { id: 'id-b', filename: 'b.pdf' },
    ]);
    expect(multi).toEqual([
      { id: 'id-a', name: 'a.pdf', content: 'Edited A' },
      { id: 'id-b', name: 'b.pdf', content: 'Edited B' },
    ]);

    // Multi-file fallback when user deleted all headers
    const fallback = parseEditedDocuments('Combined redacted notes', [
      { id: 'id-a', filename: 'a.pdf' },
      { id: 'id-b', filename: 'b.pdf' },
    ]);
    expect(fallback).toEqual([
      { id: 'id-a', name: 'a.pdf, b.pdf', content: 'Combined redacted notes' },
    ]);
  });

  it('H3: removeDocument removes the OCR chip and calls chatClearDocuments', async () => {
    const { ocrDocuments } = await import('../api/ocr');
    const { chatClearDocuments } = await import('../api/chat');
    vi.mocked(ocrDocuments).mockResolvedValue([
      { filename: 'chart.pdf', page_count: 2, text: 'Chart text' },
    ]);
    await chat.ocr.handleOcrFilesSelected(['/tmp/chart.pdf']);
    await new Promise((r) => setTimeout(r, 0));
    expect(chat.documents).toHaveLength(1);

    const id = chat.documents[0].id;
    chat.removeDocument(id);

    expect(chat.documents).toHaveLength(0);
    expect(chatClearDocuments).toHaveBeenCalledTimes(1);
  });

  it('M1: errored OCR files are excluded from chat.documents', async () => {
    const { ocrDocuments } = await import('../api/ocr');
    vi.mocked(ocrDocuments).mockResolvedValue([
      { filename: 'broken.pdf', page_count: 0, text: '', error: 'Corrupt PDF' },
      { filename: 'ok.pdf', page_count: 1, text: 'Valid content', error: null },
    ]);
    await chat.ocr.handleOcrFilesSelected(['/tmp/broken.pdf', '/tmp/ok.pdf']);
    await new Promise((r) => setTimeout(r, 0));

    expect(chat.documents).toEqual([
      { id: expect.any(String), name: 'ok.pdf', content: 'Valid content' },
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

  it('clear() wipes documents, cancels active stream, and calls chatClearDocuments', async () => {
    const { ocrDocuments } = await import('../api/ocr');
    const { chatClearDocuments } = await import('../api/chat');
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
    expect(chatClearDocuments).toHaveBeenCalled();
  });

  it('M8: chart-review mode and 5 MB hard limit use UTF-8 byte length of name + content', async () => {
    const { ocrDocuments } = await import('../api/ocr');
    // 35,000 CJK chars = 35,000 UTF-16 code units (< 96k chars),
    // but 105,000 UTF-8 bytes (> 96,000 stuffing limit)!
    vi.mocked(ocrDocuments).mockResolvedValueOnce([
      { filename: 'chart.pdf', page_count: 50, text: '病'.repeat(35_000) },
    ]);
    await chat.ocr.handleOcrFilesSelected(['/tmp/chart.pdf']);
    await new Promise((r) => setTimeout(r, 0));

    expect(chat.documentsBytes).toBeGreaterThan(CHAT_DOC_STUFFING_BYTES);
    expect(chat.chartReviewMode).toBe(true);
    expect(chat.isOverDocumentLimit).toBe(false);

    chat.ocr.clearOcr();
    vi.mocked(ocrDocuments).mockResolvedValueOnce([
      { filename: 'massive.pdf', page_count: 1000, text: 'a'.repeat(CHAT_DOC_MAX_BYTES + 10) },
    ]);
    await chat.ocr.handleOcrFilesSelected(['/tmp/massive.pdf']);
    await new Promise((r) => setTimeout(r, 0));

    expect(chat.isOverDocumentLimit).toBe(true);
  });

  it('chart-review mode stays off within the budget', async () => {
    const { ocrDocuments } = await import('../api/ocr');
    vi.mocked(ocrDocuments).mockResolvedValue([
      { filename: 'note.pdf', page_count: 2, text: 'small note' },
    ]);
    await chat.ocr.handleOcrFilesSelected(['/tmp/note.pdf']);
    await new Promise((r) => setTimeout(r, 0));
    expect(chat.chartReviewMode).toBe(false);
    expect(chat.isOverDocumentLimit).toBe(false);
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

    chat.cancel();
    const second = chat.sendMessage('question 2');
    await vi.waitFor(() => expect(resolveSecond).toBeInstanceOf(Function));
    const streamId2 = vi.mocked(chatStream).mock.calls[1]?.[1]?.streamId;
    expect(streamId2).toBeTruthy();

    rejectFirst(new OfflineCancelled('cancel'));
    await first;

    expect(isStreaming.value).toBe(true);
    expect(chat.messages[chat.messages.length - 1].role).toBe('assistant');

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

    rejectFirst(new Error('stale indexing error'));
    await first;

    expect(isStreaming.value).toBe(true);
    expect(chat.messages[chat.messages.length - 1].content).toBe('Live reply ');

    emit('chat-token', { stream_id: streamId2, content: 'continues.' });
    emit('chat-done', { stream_id: streamId2 });
    resolveSecond();
    await second;

    expect(chat.messages[chat.messages.length - 1].content).toBe('Live reply continues.');
    expect(isStreaming.value).toBe(false);
  });

  // ── Multi-page PDF/XLSX parseEditedDocuments, rAF coalescing, BM25 status, UTF-8 ──

  it('parseEditedDocuments keeps --- Page N --- and --- Sheet: ... --- inside their real documents', () => {
    const edited = [
      '--- consult.pdf ---',
      '--- Page 1 ---',
      '[REDACTED] - Metformin 500 mg',
      '',
      '--- Page 2 ---',
      'Follow up 2 weeks',
      '',
      '--- labs.xlsx ---',
      '--- Sheet: CBC ---',
      'WBC 6.4',
      '',
      '--- Sheet: Lipids ---',
      'LDL 2.1',
    ].join('\n');

    const docs = parseEditedDocuments(edited, [
      { id: 'id-consult', filename: 'consult.pdf' },
      { id: 'id-labs', filename: 'labs.xlsx' },
    ]);

    expect(docs).toEqual([
      {
        id: 'id-consult',
        name: 'consult.pdf',
        content: '--- Page 1 ---\n[REDACTED] - Metformin 500 mg\n\n--- Page 2 ---\nFollow up 2 weeks',
      },
      {
        id: 'id-labs',
        name: 'labs.xlsx',
        content: '--- Sheet: CBC ---\nWBC 6.4\n\n--- Sheet: Lipids ---\nLDL 2.1',
      },
    ]);

    // Single-file CRLF normalization
    const singleCrlf = parseEditedDocuments('--- note.pdf ---\r\nLine 1\r\nLine 2', [
      { id: 'id-note', filename: 'note.pdf' },
    ]);
    expect(singleCrlf).toEqual([{ id: 'id-note', name: 'note.pdf', content: 'Line 1\nLine 2' }]);
  });

  it('utf8ByteLength matches TextEncoder and documentsTokenEstimate aligns with UTF-8 byte budget', async () => {
    const samples = ['', 'ASCII 123', 'café naïve', '病历摘要', '🩺👍', '\ud800lone'];
    const enc = new TextEncoder();
    for (const s of samples) {
      expect(utf8ByteLength(s)).toBe(enc.encode(s).length);
    }

    const { ocrDocuments } = await import('../api/ocr');
    // 35,000 CJK chars = 105,000 UTF-8 bytes (> 96k stuffing budget) -> 26,250 tokens (> 24k)
    vi.mocked(ocrDocuments).mockResolvedValueOnce([
      { filename: 'cjk.pdf', page_count: 10, text: '病'.repeat(35_000) },
    ]);
    await chat.ocr.handleOcrFilesSelected(['/tmp/cjk.pdf']);
    await new Promise((r) => setTimeout(r, 0));

    expect(chat.chartReviewMode).toBe(true);
    expect(chat.documentsTokenEstimate).toBeGreaterThan(CHAT_DOC_BUDGET_TOKENS);
  });

  it('clears indexing streamStatus to thinking on chat-retrieval-mode (BM25 fallback)', async () => {
    const { chatStream } = await import('../api/chat');
    vi.mocked(chatStream).mockResolvedValue(undefined);

    await chat.sendMessage('check TSH');
    const sid = vi.mocked(chatStream).mock.calls[0]?.[1]?.streamId;

    emit('chat-indexing', { stream_id: sid, done: 0, total: 40 });
    expect(chat.streamStatus).toBe('indexing');
    expect(chat.indexingProgress).toEqual({ done: 0, total: 40 });

    emit('chat-retrieval-mode', { stream_id: sid, mode: 'retrieval', bm25_only: true });
    expect(chat.bm25OnlyMode).toBe(true);
    expect(chat.streamStatus).toBe('thinking');
    expect(chat.indexingProgress).toBeNull();

    emit('chat-done', { stream_id: sid, finish_reason: 'stop' });
    expect(isStreaming.value).toBe(false);
  });

  it('coalesces intra-frame chat-token deltas via requestAnimationFrame and flushes on chat-done / cancel', async () => {
    const { chatStream } = await import('../api/chat');
    vi.mocked(chatStream).mockResolvedValue(undefined);

    const rafQueue = new Map<number, FrameRequestCallback>();
    let nextRafId = 1;
    const origRaf = globalThis.requestAnimationFrame;
    const origCancelRaf = globalThis.cancelAnimationFrame;
    globalThis.requestAnimationFrame = vi.fn((cb: FrameRequestCallback) => {
      const id = nextRafId++;
      rafQueue.set(id, cb);
      return id;
    });
    globalThis.cancelAnimationFrame = vi.fn((id: number) => {
      rafQueue.delete(id);
    });

    try {
      await chat.sendMessage('stream with rAF');
      const sid1 = vi.mocked(chatStream).mock.calls[0]?.[1]?.streamId;

      // First token flushes immediately for instant TTFT.
      emit('chat-token', { stream_id: sid1, content: 'Hello' });
      expect(chat.messages[chat.messages.length - 1].content).toBe('Hello');

      // Subsequent tokens in the same frame buffer behind one rAF callback.
      emit('chat-token', { stream_id: sid1, content: ' world' });
      emit('chat-token', { stream_id: sid1, content: '!' });
      expect(rafQueue.size).toBe(1);
      expect(chat.messages[chat.messages.length - 1].content).toBe('Hello');

      // Firing the single rAF flushes both buffered tokens at once.
      const [[id, cb]] = [...rafQueue.entries()];
      rafQueue.delete(id);
      cb(16);
      expect(chat.messages[chat.messages.length - 1].content).toBe('Hello world!');

      // Buffered token right before chat-done is flushed synchronously without loss.
      emit('chat-token', { stream_id: sid1, content: ' Fin.' });
      emit('chat-done', { stream_id: sid1, finish_reason: 'stop' });
      expect(chat.messages[chat.messages.length - 1].content).toBe('Hello world! Fin.');
      expect(rafQueue.size).toBe(0);

      // Buffered token right before cancel() is flushed before appending (Cancelled).
      await chat.sendMessage('cancel with buffered token');
      const sid2 = vi.mocked(chatStream).mock.calls[1]?.[1]?.streamId;
      emit('chat-token', { stream_id: sid2, content: 'Part 1' });
      emit('chat-token', { stream_id: sid2, content: ' Part 2' });
      chat.cancel();
      expect(chat.messages[chat.messages.length - 1].content).toBe('Part 1 Part 2\n\n(Cancelled)');
      expect(rafQueue.size).toBe(0);
    } finally {
      globalThis.requestAnimationFrame = origRaf;
      globalThis.cancelAnimationFrame = origCancelRaf;
    }
  });

  it('debounces large OCR preview edits during typing and flushes synchronously before sendMessage', async () => {
    vi.useFakeTimers();
    const { ocrDocuments } = await import('../api/ocr');
    const { chatStream } = await import('../api/chat');
    let capturedDocs: Array<{ name: string; content: string }> | undefined;
    vi.mocked(chatStream).mockImplementation((_msgs, opts) => {
      capturedDocs = opts?.documents;
      return Promise.resolve();
    });

    const largeBody = 'A'.repeat(70_000);
    vi.mocked(ocrDocuments).mockResolvedValueOnce([
      { filename: 'chart.pdf', page_count: 50, text: largeBody },
    ]);
    await chat.ocr.handleOcrFilesSelected(['/tmp/chart.pdf']);
    await Promise.resolve();
    await Promise.resolve();

    const edited = `--- chart.pdf ---\n[REDACTED] ${largeBody}`;
    chat.handleOcrTextChange(edited);

    // Live textarea display updates immediately, while heavy override commit is debounced.
    expect(chat.ocrTextDisplay).toBe(edited);
    expect(chat.ocr.ocrTextOverride).toBeNull();

    // Sending immediately flushes the pending edit synchronously before building IPC payload.
    await chat.sendMessage('summarize');
    expect(capturedDocs?.[0].content.startsWith('[REDACTED] ')).toBe(true);
  });

  it('cleans up already-registered listeners when a subsequent listen() rejects', async () => {
    const { listen } = await import('@tauri-apps/api/event');
    const tokenUnlisten = vi.fn();
    vi.mocked(listen)
      .mockResolvedValueOnce(tokenUnlisten)
      .mockRejectedValueOnce(new Error('event bus unavailable'));

    await chat.sendMessage('will fail listener setup');

    expect(tokenUnlisten).toHaveBeenCalledTimes(1);
    expect(isStreaming.value).toBe(false);
    expect(chat.messages[chat.messages.length - 1].content).toBe('Error: event bus unavailable');
  });

  it('chat-reset wipes streamed and rAF-buffered pre-</think> tokens, resets streamStatus, ignores stale stream_ids, and cleans up on done', async () => {
    const { chatStream } = await import('../api/chat');
    vi.mocked(chatStream).mockResolvedValue(undefined);

    const rafQueue = new Map<number, FrameRequestCallback>();
    let nextRafId = 1;
    const origRaf = globalThis.requestAnimationFrame;
    const origCancelRaf = globalThis.cancelAnimationFrame;
    globalThis.requestAnimationFrame = vi.fn((cb: FrameRequestCallback) => {
      const id = nextRafId++;
      rafQueue.set(id, cb);
      return id;
    });
    globalThis.cancelAnimationFrame = vi.fn((id: number) => {
      rafQueue.delete(id);
    });

    try {
      await chat.sendMessage('reasoning leak check');
      const sid = vi.mocked(chatStream).mock.calls[0]?.[1]?.streamId;
      expect(listeners.get('chat-reset')).toHaveLength(1);

      // First token flushes immediately; second token queues in rAF buffer.
      emit('chat-token', { stream_id: sid, content: 'Leaked thought step 1. ' });
      emit('chat-token', { stream_id: sid, content: 'Buffered thought step 2.' });
      expect(chat.streamStatus).toBe('streaming');
      expect(chat.messages[chat.messages.length - 1].content).toBe('Leaked thought step 1. ');
      expect(rafQueue.size).toBe(1);

      // Stale chat-reset from another stream must be ignored.
      emit('chat-reset', { stream_id: 'other-stream' });
      expect(chat.messages[chat.messages.length - 1].content).toBe('Leaked thought step 1. ');
      expect(chat.streamStatus).toBe('streaming');
      expect(rafQueue.size).toBe(1);

      // Matching chat-reset cancels the queued rAF delta, clears message content, and returns to 'thinking'.
      emit('chat-reset', { stream_id: sid });
      expect(rafQueue.size).toBe(0);
      expect(chat.messages[chat.messages.length - 1].content).toBe('');
      expect(chat.streamStatus).toBe('thinking');

      // Subsequent post-</think> answer tokens render cleanly without any leaked prefix.
      emit('chat-token', { stream_id: sid, content: 'Final answer' });
      emit('chat-token', { stream_id: sid, content: ' for clinician.' });
      expect(chat.streamStatus).toBe('streaming');
      emit('chat-done', { stream_id: sid, finish_reason: 'stop' });

      expect(chat.messages[chat.messages.length - 1].content).toBe('Final answer for clinician.');
      expect(isStreaming.value).toBe(false);
      expect(listeners.get('chat-reset')).toHaveLength(0);
    } finally {
      globalThis.requestAnimationFrame = origRaf;
      globalThis.cancelAnimationFrame = origCancelRaf;
    }
  });
});
