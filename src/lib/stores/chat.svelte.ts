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
/** Threshold above which OCR preview typing debounces heavy document parsing. */
const LARGE_OCR_EDIT_CHARS = 64_000;
const OCR_EDIT_DEBOUNCE_MS = 150;

/** UTF-8 byte length of a JS string (matches Rust `str::len()`) without
 *  allocating a temporary `Uint8Array` buffer (critical for multi-MB charts). */
export function utf8ByteLength(text: string): number {
  let bytes = 0;
  const len = text.length;
  for (let i = 0; i < len; i++) {
    const code = text.charCodeAt(i);
    if (code < 0x80) {
      bytes += 1;
    } else if (code < 0x800) {
      bytes += 2;
    } else if (code >= 0xd800 && code <= 0xdbff) {
      if (i + 1 < len) {
        const next = text.charCodeAt(i + 1);
        if (next >= 0xdc00 && next <= 0xdfff) {
          bytes += 4;
          i++;
          continue;
        }
      }
      bytes += 3;
    } else {
      bytes += 3;
    }
  }
  return bytes;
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

export type StreamStatus = 'idle' | 'indexing' | 'thinking' | 'streaming' | 'waiting';

/**
 * Parse a manual `ocrTextOverride` edit back into chat document items so
 * dosage corrections and PHI redactions made in the editable preview are
 * faithfully sent to `chat_stream`.
 */
export function parseEditedDocuments(
  overrideText: string,
  doneFiles: Array<{ id: string; filename: string }>,
): ChatDocumentItem[] {
  const normalized = overrideText.replace(/\r\n?/g, '\n');

  if (doneFiles.length === 0) {
    return normalized.trim().length > 0
      ? [{ id: 'edited-0', name: 'edited-document.txt', content: normalized }]
      : [];
  }

  if (doneFiles.length === 1) {
    const file = doneFiles[0];
    const header = `--- ${file.filename} ---\n`;
    const body = normalized.startsWith(header) ? normalized.slice(header.length) : normalized;
    if (body.length === 0) return [];
    return [{ id: file.id, name: file.filename, content: body }];
  }

  // Multiple done files: parse `--- <filename> ---` section headers produced
  // by `useOcr`. Only treat a `--- ... ---` line as a document boundary when
  // its name matches an unconsumed filename from `doneFiles`, so internal OCR
  // markers (`--- Page 1 ---`, `--- Sheet: Labs ---`) stay inside their
  // document's content. Fall back to a single combined edited document if all
  // headers were removed by the user.
  // eslint-disable-next-line svelte/prefer-svelte-reactivity -- transient lookup maps, not reactive state
  const remainingCounts = new Map<string, number>();
  // eslint-disable-next-line svelte/prefer-svelte-reactivity -- transient lookup maps, not reactive state
  const idQueues = new Map<string, string[]>();
  for (const f of doneFiles) {
    remainingCounts.set(f.filename, (remainingCounts.get(f.filename) ?? 0) + 1);
    const q = idQueues.get(f.filename);
    if (q) q.push(f.id);
    else idQueues.set(f.filename, [f.id]);
  }

  const lines = normalized.split('\n');
  const sections: Array<{ name: string; lines: string[] }> = [];
  let current: { name: string; lines: string[] } | null = null;
  let preamble: string[] = [];

  for (const line of lines) {
    const m = line.match(/^--- (.+) ---$/);
    const candidateName = m?.[1];
    const remaining = candidateName !== undefined ? (remainingCounts.get(candidateName) ?? 0) : 0;
    if (candidateName !== undefined && remaining > 0) {
      remainingCounts.set(candidateName, remaining - 1);
      if (current) {
        sections.push(current);
      } else if (preamble.some((l) => l.length > 0)) {
        sections.push({ name: doneFiles[0].filename, lines: preamble });
      }
      preamble = [];
      current = { name: candidateName, lines: [] };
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
    if (normalized.length === 0) return [];
    return [
      {
        id: doneFiles[0].id,
        name: doneFiles.map((f) => f.filename).join(', '),
        content: normalized,
      },
    ];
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
  /** PHI-free queue/retry message for the active local provider request. */
  waitingMessage = $state<string | null>(null);
  /** Chunk progress emitted during chart-review indexing (`chat-indexing`). */
  indexingProgress = $state<IndexingProgress | null>(null);
  /** True when the backend reported BM25/FTS5-only retrieval (no semantic embeddings). */
  bm25OnlyMode = $state<boolean>(false);

  // Conversation-scanned documents (drop → OCR). Once-off by design: they
  // live only as long as the conversation — clear() wipes them, a restart
  // wipes them, nothing is persisted or synced.
  readonly ocr = useOcr();

  // Pending large OCR preview edit buffered during typing so multi-MB charts
  // do not re-run `parseEditedDocuments` + UTF-8 byte scans on every keystroke.
  private _pendingOcrEdit = $state<string | null>(null);
  private _ocrEditDebounceTimer: ReturnType<typeof setTimeout> | null = null;

  /** Live OCR text shown in the preview textarea (reflects buffered edits immediately). */
  ocrTextDisplay = $derived(this._pendingOcrEdit ?? this.ocr.ocrTextDisplay);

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

  /** Conservative token estimate derived from UTF-8 bytes so displayed ratios
   *  align with `CHAT_DOC_STUFFING_BYTES` (96,000 bytes = 24,000 tokens). */
  documentsTokenEstimate = $derived(
    this.documents.reduce((n, d) => n + estimateTokens(utf8ByteLength(d.content)), 0),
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
  private _resetUnlisten: UnlistenFn | null = null;
  private _doneUnlisten: UnlistenFn | null = null;
  private _errorUnlisten: UnlistenFn | null = null;
  private _thinkingUnlisten: UnlistenFn | null = null;
  private _waitingUnlisten: UnlistenFn | null = null;
  private _indexingUnlisten: UnlistenFn | null = null;
  private _retrievalModeUnlisten: UnlistenFn | null = null;
  private _safetyTimeout: ReturnType<typeof setTimeout> | null = null;
  private _abortController: AbortController | null = null;
  // Streaming token coalescing buffer (flushed once per animation frame).
  private _pendingTokenDelta = '';
  private _tokenRaf: number | null = null;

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

  /** Handle OCR preview edits, debouncing expensive multi-MB document parsing
   *  while keeping the preview text immediately responsive. */
  handleOcrTextChange(text: string) {
    if (this._ocrEditDebounceTimer !== null) {
      clearTimeout(this._ocrEditDebounceTimer);
      this._ocrEditDebounceTimer = null;
    }
    if (text.length < LARGE_OCR_EDIT_CHARS) {
      this._pendingOcrEdit = null;
      this.ocr.handleOcrTextChange(text);
      return;
    }
    this._pendingOcrEdit = text;
    this._ocrEditDebounceTimer = setTimeout(() => {
      this._ocrEditDebounceTimer = null;
      if (this._pendingOcrEdit !== null) {
        const committed = this._pendingOcrEdit;
        this._pendingOcrEdit = null;
        this.ocr.handleOcrTextChange(committed);
      }
    }, OCR_EDIT_DEBOUNCE_MS);
  }

  /** Synchronously commit any debounced OCR preview edit (called before send,
   *  file add, or file removal so edits are never lost). */
  flushPendingOcrEdit() {
    if (this._ocrEditDebounceTimer !== null) {
      clearTimeout(this._ocrEditDebounceTimer);
      this._ocrEditDebounceTimer = null;
    }
    if (this._pendingOcrEdit !== null) {
      const committed = this._pendingOcrEdit;
      this._pendingOcrEdit = null;
      this.ocr.handleOcrTextChange(committed);
    }
  }

  private _discardPendingOcrEdit() {
    if (this._ocrEditDebounceTimer !== null) {
      clearTimeout(this._ocrEditDebounceTimer);
      this._ocrEditDebounceTimer = null;
    }
    this._pendingOcrEdit = null;
  }

  handleOcrFilesSelected(paths: string[]) {
    this.flushPendingOcrEdit();
    return this.ocr.handleOcrFilesSelected(paths);
  }

  /** Remove one attached document and drop the backend chart-review index so
   *  removed PHI never stays resident in RAM. */
  removeDocument(id: string) {
    this.flushPendingOcrEdit();
    this.ocr.handleRemoveOcrFile(id);
    this.bm25OnlyMode = false;
    void chatApi.chatClearDocuments().catch(() => {});
  }

  private _clearTokenBuffer() {
    if (this._tokenRaf !== null && typeof cancelAnimationFrame === 'function') {
      cancelAnimationFrame(this._tokenRaf);
    }
    this._tokenRaf = null;
    this._pendingTokenDelta = '';
  }

  private _flushPendingTokens() {
    if (this._tokenRaf !== null && typeof cancelAnimationFrame === 'function') {
      cancelAnimationFrame(this._tokenRaf);
    }
    this._tokenRaf = null;
    if (!this._pendingTokenDelta) return;
    const delta = this._pendingTokenDelta;
    this._pendingTokenDelta = '';
    this.appendToLast(delta);
  }

  private _enqueueTokenDelta(delta: string) {
    if (!delta) return;
    const last = this.messages[this.messages.length - 1];
    // Flush synchronously when rAF is unavailable (e.g. Node tests) or on the
    // very first token so TTFT feels instant and non-empty state is immediate.
    if (typeof requestAnimationFrame !== 'function' || (last && last.content === '' && !this._pendingTokenDelta)) {
      this.appendToLast(delta);
      return;
    }
    this._pendingTokenDelta += delta;
    if (this._tokenRaf === null) {
      this._tokenRaf = requestAnimationFrame(() => {
        this._flushPendingTokens();
      });
    }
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
    this._clearTokenBuffer();
    this._activeStreamId = null;
    this._clearSafetyTimeout();
    this._abortController = null;
    this._tokenUnlisten?.();
    this._tokenUnlisten = null;
    this._resetUnlisten?.();
    this._resetUnlisten = null;
    this._doneUnlisten?.();
    this._doneUnlisten = null;
    this._errorUnlisten?.();
    this._errorUnlisten = null;
    this._thinkingUnlisten?.();
    this._thinkingUnlisten = null;
    this._waitingUnlisten?.();
    this._waitingUnlisten = null;
    this._indexingUnlisten?.();
    this._indexingUnlisten = null;
    this._retrievalModeUnlisten?.();
    this._retrievalModeUnlisten = null;
    this.streamStatus = 'idle';
    this.waitingMessage = null;
    this.indexingProgress = null;
    this.stopStreaming();
  }

  /** Explicitly cancel an active stream: notify the backend scoped to the
   *  active `stream_id`, abort any pending offline-dialog retry, tear down
   *  local listeners, and clean up/annotate the trailing assistant bubble. */
  cancel(opts?: { silent?: boolean }) {
    const activeId = this._activeStreamId;
    const controller = this._abortController;
    if (opts?.silent) {
      this._clearTokenBuffer();
    } else {
      this._flushPendingTokens();
    }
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
    this.flushPendingOcrEdit();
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
          this._flushPendingTokens();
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
          this.waitingMessage = null;
          this.indexingProgress = null;
          this._enqueueTokenDelta(event.payload.content);
          armSafetyTimeout('(Stream timed out)');
        },
      );
      if (isStale()) {
        tokenUnlisten();
        return;
      }
      this._tokenUnlisten = tokenUnlisten;

      const resetUnlisten = await listen<{ stream_id: string }>('chat-reset', (event) => {
        if (!isMine(event.payload)) return;
        this._clearTokenBuffer();
        const last = this.messages[this.messages.length - 1];
        if (last && last.role === 'assistant') {
          last.content = '';
        }
        this.streamStatus = 'thinking';
        this.waitingMessage = null;
        armSafetyTimeout('(Stream timed out)');
      });
      if (isStale()) {
        resetUnlisten();
        return;
      }
      this._resetUnlisten = resetUnlisten;

      const thinkingUnlisten = await listen<{ stream_id: string; chars: number }>(
        'chat-thinking',
        (event) => {
          if (!isMine(event.payload)) return;
          this.waitingMessage = null;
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

      const waitingUnlisten = await listen<{ stream_id: string; message: string }>(
        'chat-waiting',
        (event) => {
          if (!isMine(event.payload)) return;
          this.streamStatus = 'waiting';
          this.waitingMessage = event.payload.message;
          this.indexingProgress = null;
          // Waiting heartbeats are activity too: a busy local server may
          // legitimately queue this request for longer than five minutes.
          armSafetyTimeout('(Stream timed out — waiting for local AI server)');
        },
      );
      if (isStale()) {
        waitingUnlisten();
        return;
      }
      this._waitingUnlisten = waitingUnlisten;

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
        // Retrieval/indexing has completed (or degraded to BM25); transition
        // out of 'indexing' so the UI doesn't stall on "Indexing chart…" during
        // LLM prefill.
        if (this.streamStatus === 'indexing') {
          this.streamStatus = 'thinking';
          this.indexingProgress = null;
        }
        armSafetyTimeout('(Stream timed out)');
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
        this._flushPendingTokens();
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
          this._flushPendingTokens();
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
      this._flushPendingTokens();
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
    this._discardPendingOcrEdit();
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
