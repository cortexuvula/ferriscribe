import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import * as chatApi from '../api/chat';
import type { ChatMessageInput } from '../api/chat';
import type { ChatMessage, ToolCallRecord } from '../types';
import { formatError } from '../types/errors';
import { OfflineCancelled } from '../api/invokeWithOfflineHandling';
import { useOcr } from '../composables/useOcr.svelte';

/** Conservative token estimate for English clinical text (~4 chars/token). */
export function estimateTokens(chars: number): number {
  return Math.ceil(chars / 4);
}

/**
 * Document-stuffing budget for the conversation (24k tokens ≈ 96k UTF-8 bytes).
 * Documents at or below `CHAT_DOC_STUFFING_BYTES` are sent whole; above it the
 * backend switches to chart-review retrieval mode (`commands/chat_docs.rs`).
 */
export const CHAT_DOC_BUDGET_TOKENS = 24_000;
/** Exact byte lockstep with backend `chat_docs::STUFFING_CHAR_LIMIT`. */
export const CHAT_DOC_STUFFING_BYTES = 96_000;
/** Exact byte lockstep with backend `chat_docs::MAX_RETRIEVAL_CHAR_LIMIT`. */
export const CHAT_DOC_MAX_BYTES = 5_000_000;
/** Per-IPC history budget safely below backend `MAX_HISTORY_CHARS` (200k). */
export const CHAT_HISTORY_MAX_BYTES = 195_000;

const SAFETY_TIMEOUT_MS = 5 * 60 * 1000;

const utf8Encoder = new TextEncoder();

/** UTF-8 byte length of a JS string (matches Rust `str::len()`). */
export function utf8ByteLength(text: string): number {
  return utf8Encoder.encode(text).length;
}

export interface ChatMessageEntry extends ChatMessage {
  /** True when backend reported `finish_reason === 'length'` (output hit token limit). */
  truncated?: boolean;
}

export interface ChatDocumentItem {
  id: string;
  name: string;
  content: string;
}

export interface IndexingProgress {
  done: number;
  total: number;
}

export type StreamStatus = 'idle' | 'indexing' | 'thinking' | 'streaming';

/**
 * Parse a manual `ocrTextOverride` edit back into chat document items so
 * dosage corrections and PHI redactions made in the editable preview are
 * faithfully sent to `chat_stream`.
 */
export function parseEditedDocuments(
  overrideText: string,
  doneFiles: Array<{ id: string; filename: string }>,
): ChatDocumentItem[] {
  if (doneFiles.length === 0) {
    return overrideText.trim().length > 0
      ? [{ id: 'edited-0', name: 'edited-document.txt', content: overrideText }]
      : [];
  }

  if (doneFiles.length === 1) {
    const file = doneFiles[0];
    const header = `--- ${file.filename} ---\n`;
    const body = overrideText.startsWith(header) ? overrideText.slice(header.length) : overrideText;
    if (body.length === 0) return [];
    return [{ id: file.id, name: file.filename, content: body }];
  }

  // Multiple done files: parse `--- <filename> ---` section headers produced
  // by `useOcr`. Fall back to a single combined edited document if headers
  // were removed by the user.
  const lines = overrideText.replace(/\r\n?/g, '\n').split('\n');
  const sections: Array<{ name: string; lines: string[] }> = [];
  let current: { name: string; lines: string[] } | null = null;
  let preamble: string[] = [];

  for (const line of lines) {
    const m = line.match(/^--- (.+) ---$/);
    if (m) {
      if (current) {
        sections.push(current);
      } else if (preamble.some((l) => l.length > 0)) {
        sections.push({ name: doneFiles[0].filename, lines: preamble });
      }
      preamble = [];
      current = { name: m[1], lines: [] };
    } else if (current) {
      current.lines.push(line);
    } else {
      preamble.push(line);
    }
  }
  if (current) {
    sections.push(current);
  }

  if (sections.length === 0) {
    if (overrideText.length === 0) return [];
    return [
      {
        id: doneFiles[0].id,
        name: doneFiles.map((f) => f.filename).join(', '),
        content: overrideText,
      },
    ];
  }

  // Assign stable chip IDs via a per-filename FIFO queue so duplicate
  // basenames remain uniquely keyed.
  // eslint-disable-next-line svelte/prefer-svelte-reactivity -- transient lookup map, not reactive state
  const idQueues = new Map<string, string[]>();
  for (const f of doneFiles) {
    const q = idQueues.get(f.filename);
    if (q) q.push(f.id);
    else idQueues.set(f.filename, [f.id]);
  }

  const parsed: ChatDocumentItem[] = [];
  sections.forEach((sec, idx) => {
    const secLines = [...sec.lines];
    // Strip the single blank separator line `useOcr` joins between sections.
    if (idx < sections.length - 1 && secLines.length > 0 && secLines[secLines.length - 1] === '') {
      secLines.pop();
    }
    const content = secLines.join('\n');
    if (content.length === 0) return;
    const q = idQueues.get(sec.name);
    const id = q && q.length > 0 ? q.shift()! : `edited-${idx}`;
    parsed.push({ id, name: sec.name, content });
  });

  return parsed;
}

/**
 * Newest-first sliding window on IPC chat history so long conversations never
 * trip backend `MAX_HISTORY_CHARS` (200k bytes) while preserving full UI
 * scrollback. Always keeps at least the newest message and never starts with
 * an orphaned `assistant` turn (strict role-alternation templates).
 */
export function trimApiMessages(
  messages: ChatMessageInput[],
  maxBytes: number = CHAT_HISTORY_MAX_BYTES,
): ChatMessageInput[] {
  if (messages.length === 0) return [];
  const kept: ChatMessageInput[] = [];
  let usedBytes = 0;

  for (let i = messages.length - 1; i >= 0; i--) {
    const msg = messages[i];
    const cost = utf8ByteLength(msg.content);
    if (kept.length > 0 && usedBytes + cost > maxBytes) {
      break;
    }
    usedBytes += cost;
    kept.push(msg);
  }

  kept.reverse();
  while (kept.length > 1 && kept[0].role === 'assistant') {
    kept.shift();
  }
  return kept;
}

function generateId(): string {
  return `msg-${Date.now()}-${Math.random().toString(36).slice(2, 9)}`;
}

class StreamingStore {
  value = $state<boolean>(false);
}

export const isStreaming = new StreamingStore();

class ChatStore {
  messages = $state<ChatMessageEntry[]>([]);

  /** Live phase of the active stream for subtle UI status feedback. */
  streamStatus = $state<StreamStatus>('idle');
  /** Chunk progress emitted during chart-review indexing (`chat-indexing`). */
  indexingProgress = $state<IndexingProgress | null>(null);
  /** True when the backend reported BM25/FTS5-only retrieval (no semantic embeddings). */
  bm25OnlyMode = $state<boolean>(false);

  // Conversation-scanned documents (drop → OCR). Once-off by design: they
  // live only as long as the conversation — clear() wipes them, a restart
  // wipes them, nothing is persisted or synced.
  readonly ocr = useOcr();

  get isStreaming(): boolean {
    return isStreaming.value;
  }

  /**
   * Done-OCR files as chat documents (preserving chip `id` for unique list
   * keying). Respects manual edits made in the editable OCR preview
   * (`ocr.ocrTextOverride`) so dosage corrections and PHI redactions are
   * always sent to the backend.
   */
  documents = $derived.by<ChatDocumentItem[]>(() => {
    const doneFiles = this.ocr.ocrFiles.filter((f) => f.status === 'done' && !f.error && f.text);
    const override = this.ocr.ocrTextOverride;
    if (override !== null && override !== undefined) {
      return parseEditedDocuments(override, doneFiles);
    }
    return doneFiles.map((f) => ({
      id: f.id,
      name: f.filename,
      content: f.text ?? '',
    }));
  });

  /** Total UTF-8 bytes of `name + content` across attached documents (matches backend). */
  documentsBytes = $derived(
    this.documents.reduce((n, d) => n + utf8ByteLength(d.name) + utf8ByteLength(d.content), 0),
  );

  documentsTokenEstimate = $derived(
    this.documents.reduce((n, d) => n + estimateTokens(d.content.length), 0),
  );

  documentsOverBudget = $derived(this.documentsBytes > CHAT_DOC_STUFFING_BYTES);

  /** True when attached documents exceed the backend's 5 MB hard retrieval cap. */
  isOverDocumentLimit = $derived(this.documentsBytes > CHAT_DOC_MAX_BYTES);

  /**
   * Chart-review mode: the conversation's documents are too large to stuff
   * whole, so the backend indexes them once and answers from retrieved,
   * cited excerpts. See commands/chat_docs.rs.
   */
  chartReviewMode = $derived(this.documentsOverBudget);

  // Active stream cleanup handles — set during sendMessage, cleared by teardown/cancel.
  private _tokenUnlisten: UnlistenFn | null = null;
  private _doneUnlisten: UnlistenFn | null = null;
  private _errorUnlisten: UnlistenFn | null = null;
  private _thinkingUnlisten: UnlistenFn | null = null;
  private _indexingUnlisten: UnlistenFn | null = null;
  private _retrievalModeUnlisten: UnlistenFn | null = null;
  private _safetyTimeout: ReturnType<typeof setTimeout> | null = null;
  private _abortController: AbortController | null = null;

  /**
   * The backend stream this store is currently attached to. Chat events are
   * global and workers outlive their listeners; every payload carries its
   * `stream_id`, and anything not matching the active id is discarded.
   */
  private _activeStreamId: string | null = null;

  addUserMessage(content: string) {
    const msg: ChatMessageEntry = {
      id: generateId(),
      role: 'user',
      content,
      timestamp: new Date().toISOString(),
    };
    this.messages.push(msg);
  }

  addAssistantMessage(content: string, agent?: string, tool_calls?: ToolCallRecord[]) {
    const msg: ChatMessageEntry = {
      id: generateId(),
      role: 'assistant',
      content,
      timestamp: new Date().toISOString(),
      agent,
      tool_calls,
    };
    this.messages.push(msg);
  }

  /** Mutate the trailing message content in place (O(1) under Svelte 5 proxies). */
  appendToLast(delta: string) {
    if (this.messages.length === 0) return;
    this.messages[this.messages.length - 1].content += delta;
  }

  /**
   * Append a status/error notice to the last message, separating with a blank
   * line (`\n\n`) ONLY when the message already has content. Leading newlines
   * passed by callers are stripped so fresh placeholders never render blank
   * leading lines.
   */
  appendOrOverwriteLast(text: string) {
    if (this.messages.length === 0) return;
    const last = this.messages[this.messages.length - 1];
    const clean = text.replace(/^\n+/, '');
    last.content = last.content === '' ? clean : `${last.content}\n\n${clean}`;
  }

  startStreaming() {
    const msg: ChatMessageEntry = {
      id: generateId(),
      role: 'assistant',
      content: '',
      timestamp: new Date().toISOString(),
    };
    this.messages.push(msg);
    isStreaming.value = true;
  }

  stopStreaming() {
    isStreaming.value = false;
  }

  /** Remove one attached document and drop the backend chart-review index so
   *  removed PHI never stays resident in RAM. */
  removeDocument(id: string) {
    this.ocr.handleRemoveOcrFile(id);
    this.bm25OnlyMode = false;
    void chatApi.chatClearDocuments().catch(() => {});
  }

  private _clearSafetyTimeout() {
    if (this._safetyTimeout) {
      clearTimeout(this._safetyTimeout);
      this._safetyTimeout = null;
    }
  }

  /** Local listener/timer teardown without sending `chat_cancel_stream` to
   *  the backend (used on normal `chat-done`, `chat-error`, and `chatStream`
   *  rejection paths). */
  private _teardown() {
    this._activeStreamId = null;
    this._clearSafetyTimeout();
    this._abortController = null;
    this._tokenUnlisten?.();
    this._tokenUnlisten = null;
    this._doneUnlisten?.();
    this._doneUnlisten = null;
    this._errorUnlisten?.();
    this._errorUnlisten = null;
    this._thinkingUnlisten?.();
    this._thinkingUnlisten = null;
    this._indexingUnlisten?.();
    this._indexingUnlisten = null;
    this._retrievalModeUnlisten?.();
    this._retrievalModeUnlisten = null;
    this.streamStatus = 'idle';
    this.indexingProgress = null;
    this.stopStreaming();
  }

  /** Explicitly cancel an active stream: notify the backend scoped to the
   *  active `stream_id`, abort any pending offline-dialog retry, tear down
   *  local listeners, and clean up/annotate the trailing assistant bubble. */
  cancel(opts?: { silent?: boolean }) {
    const activeId = this._activeStreamId;
    const controller = this._abortController;
    this._teardown();

    if (controller && !controller.signal.aborted) {
      controller.abort();
    }

    if (activeId) {
      void chatApi.chatCancelStream(activeId).catch(() => {});
      if (!opts?.silent && this.messages.length > 0) {
        const last = this.messages[this.messages.length - 1];
        if (last.role === 'assistant') {
          if (last.content === '') {
            this.messages.pop();
          } else if (!last.content.endsWith('(Cancelled)')) {
            this.appendOrOverwriteLast('(Cancelled)');
          }
        }
      }
    }
  }

  async sendMessage(content: string) {
    if (this._activeStreamId) {
      this.cancel();
    } else {
      this._teardown();
    }
    this.addUserMessage(content);
    this.startStreaming();
    this.streamStatus = this.chartReviewMode ? 'indexing' : 'thinking';
    this.indexingProgress = null;

    // This send's stream identity — generated here, echoed by the backend
    // in every payload, used to filter global events below.
    const streamId = `stream-${Date.now()}-${Math.random().toString(36).slice(2, 9)}`;
    this._activeStreamId = streamId;
    const abortController = new AbortController();
    this._abortController = abortController;

    const isStale = () => this._activeStreamId !== streamId;
    const isMine = (payload: { stream_id?: string } | null | undefined) =>
      !isStale() && payload?.stream_id === streamId;

    let cleaned = false;

    const teardown = () => {
      if (cleaned || isStale()) return;
      cleaned = true;
      this._teardown();
    };

    const armSafetyTimeout = (timeoutMessage: string) => {
      this._clearSafetyTimeout();
      if (cleaned || isStale()) return;
      this._safetyTimeout = setTimeout(() => {
        if (!cleaned && !isStale()) {
          cleaned = true;
          this.appendOrOverwriteLast(timeoutMessage);
          this.cancel({ silent: true });
        }
      }, SAFETY_TIMEOUT_MS);
    };

    armSafetyTimeout('(Stream timed out — no response received)');

    try {
      const tokenUnlisten = await listen<{ stream_id: string; content: string }>(
        'chat-token',
        (event) => {
          if (!isMine(event.payload)) return; // stale stream draining out
          this.streamStatus = 'streaming';
          this.indexingProgress = null;
          this.appendToLast(event.payload.content);
          armSafetyTimeout('(Stream timed out)');
        },
      );
      if (isStale()) {
        tokenUnlisten();
        return;
      }
      this._tokenUnlisten = tokenUnlisten;

      const thinkingUnlisten = await listen<{ stream_id: string; chars: number }>(
        'chat-thinking',
        (event) => {
          if (!isMine(event.payload)) return;
          if (this.streamStatus !== 'streaming') {
            this.streamStatus = 'thinking';
          }
          armSafetyTimeout('(Stream timed out)');
        },
      );
      if (isStale()) {
        thinkingUnlisten();
        return;
      }
      this._thinkingUnlisten = thinkingUnlisten;

      const indexingUnlisten = await listen<{
        stream_id: string;
        done: number;
        total: number;
      }>('chat-indexing', (event) => {
        if (!isMine(event.payload)) return;
        this.streamStatus = 'indexing';
        this.indexingProgress = {
          done: event.payload.done,
          total: event.payload.total,
        };
        armSafetyTimeout('(Stream timed out — indexing stalled)');
      });
      if (isStale()) {
        indexingUnlisten();
        return;
      }
      this._indexingUnlisten = indexingUnlisten;

      const retrievalModeUnlisten = await listen<{
        stream_id: string;
        mode: 'stuffing' | 'retrieval';
        bm25_only: boolean;
      }>('chat-retrieval-mode', (event) => {
        if (!isMine(event.payload)) return;
        this.bm25OnlyMode = event.payload.mode === 'retrieval' && Boolean(event.payload.bm25_only);
      });
      if (isStale()) {
        retrievalModeUnlisten();
        return;
      }
      this._retrievalModeUnlisten = retrievalModeUnlisten;

      const doneUnlisten = await listen<{
        stream_id: string;
        finish_reason?: string | null;
        usage?: {
          input_tokens?: number;
          output_tokens?: number;
          prompt_tokens?: number;
          completion_tokens?: number;
        } | null;
      }>('chat-done', (event) => {
        if (!isMine(event.payload)) return;
        const last = this.messages[this.messages.length - 1];
        if (last && last.role === 'assistant') {
          if (event.payload.finish_reason === 'cancelled') {
            if (last.content === '') {
              this.messages.pop();
            } else if (!last.content.endsWith('(Cancelled)')) {
              this.appendOrOverwriteLast('(Cancelled)');
            }
          } else {
            if (event.payload.finish_reason === 'length') {
              last.truncated = true;
            }
            if (last.content === '') {
              last.content = '(No response generated — the model returned an empty reply)';
            }
          }
        }
        teardown();
      });
      if (isStale()) {
        doneUnlisten();
        return;
      }
      this._doneUnlisten = doneUnlisten;

      const errorUnlisten = await listen<{ stream_id: string; message: string } | string>(
        'chat-error',
        (event) => {
          if (isStale()) return;
          const payload = event.payload;
          if (typeof payload === 'object' && payload !== null) {
            if (!isMine(payload)) return;
          }
          this.appendOrOverwriteLast(`Error: ${formatError(payload)}`);
          teardown();
        },
      );
      if (isStale()) {
        errorUnlisten();
        return;
      }
      this._errorUnlisten = errorUnlisten;

      // Build messages for the API — exclude empty streaming placeholder and
      // apply a newest-first UTF-8 byte sliding window so long conversations
      // stay below backend `MAX_HISTORY_CHARS` (200k bytes).
      const rawMessages: ChatMessageInput[] = this.messages
        .filter((m) => m.role === 'user' || (m.role === 'assistant' && m.content))
        .map((m) => ({ role: m.role, content: m.content }));
      const apiMessages = trimApiMessages(rawMessages);

      // Strip local UI key (`id`) before building the IPC payload.
      const payloadDocuments =
        this.documents.length > 0
          ? this.documents.map(({ name, content: docContent }) => ({
              name,
              content: docContent,
            }))
          : undefined;

      await chatApi.chatStream(apiMessages, {
        documents: payloadDocuments,
        streamId,
        signal: abortController.signal,
        onOfflineWaitStart: () => {
          this._clearSafetyTimeout();
        },
        onOfflineWaitEnd: () => {
          if (!cleaned && !isStale()) {
            armSafetyTimeout('(Stream timed out — no response received)');
          }
        },
      });
    } catch (e) {
      // A cancelled or superseded stream must never mutate a newer stream's
      // messages or tear down the newer stream's listeners.
      if (isStale()) return;
      if (e instanceof OfflineCancelled) {
        // Remove the empty streaming placeholder; the dialog already informed the user.
        const last = this.messages[this.messages.length - 1];
        if (last && last.role === 'assistant' && last.content === '') {
          this.messages.pop();
        }
        teardown();
        return;
      }
      this.appendOrOverwriteLast(`Error: ${formatError(e) || 'Chat failed'}`);
      teardown();
    }
  }

  clear() {
    this.cancel({ silent: true });
    this.messages = [];
    this.ocr.clearOcr();
    this.bm25OnlyMode = false;
    this.streamStatus = 'idle';
    this.indexingProgress = null;
    isStreaming.value = false;
    // Drop the backend's conversation index (chart-review mode). Best-effort
    // — a dropped index only costs a rebuild on the next oversized send.
    void chatApi.chatClearDocuments().catch(() => {});
  }
}

export const chat = new ChatStore();
