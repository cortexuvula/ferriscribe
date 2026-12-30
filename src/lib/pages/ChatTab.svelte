<script lang="ts">
  import { onDestroy, tick, untrack } from 'svelte';
  import {
    chat,
    isStreaming,
    CHAT_DOC_BUDGET_TOKENS,
    estimateTokens,
    utf8ByteLength,
  } from '../stores/chat.svelte';
  import { anyOverlayOpen } from '../stores/overlay';
  import ChatMessage from '../components/ChatMessage.svelte';
  import OcrDropZone from '../components/OcrDropZone.svelte';
  import ConfirmDialog from '../components/ConfirmDialog.svelte';

  let input = $state('');
  let messagesEl: HTMLDivElement | undefined = $state();
  let userNearBottom = $state(true);
  let scrollRaf: number | null = null;

  // Streaming lives on the singleton `chat` store so switching tabs does NOT
  // abort an in-flight response or chart-review indexing; only cancel pending
  // animation frames owned by this view on unmount.
  onDestroy(() => {
    if (scrollRaf !== null && typeof cancelAnimationFrame === 'function') {
      cancelAnimationFrame(scrollRaf);
      scrollRaf = null;
    }
  });

  function scheduleScrollToBottom() {
    if (scrollRaf !== null) return;
    const perform = () => {
      scrollRaf = null;
      void tick().then(() => {
        if (messagesEl && userNearBottom) {
          messagesEl.scrollTop = messagesEl.scrollHeight;
        }
      });
    };
    if (typeof requestAnimationFrame === 'function') {
      scrollRaf = requestAnimationFrame(perform);
    } else {
      perform();
    }
  }

  function onScroll(e: Event) {
    const el = e.currentTarget as HTMLElement;
    // "Near bottom" = within 100px of the bottom
    userNearBottom = el.scrollHeight - el.scrollTop - el.clientHeight < 100;
  }

  // Auto-scroll to bottom on new messages or incoming streaming deltas only
  // when the user is already near the bottom. `untrack` keeps scrolling back
  // into the 100px threshold from yanking scroll position with no new content.
  $effect(() => {
    const count = chat.messages.length;
    const lastLen = count > 0 ? chat.messages[count - 1].content.length : 0;
    const status = chat.streamStatus;
    void lastLen;
    void status;
    if (count > 0 && untrack(() => userNearBottom)) {
      scheduleScrollToBottom();
    }
  });

  const sendBlockedByOcr = $derived(chat.ocr.ocrLoading);
  const sendBlockedByLimit = $derived(chat.isOverDocumentLimit);
  const canSend = $derived(
    Boolean(input.trim()) && !isStreaming.value && !sendBlockedByOcr && !sendBlockedByLimit,
  );

  async function sendMessage() {
    const text = input.trim();
    if (!text || isStreaming.value || sendBlockedByOcr || sendBlockedByLimit) return;

    input = '';
    userNearBottom = true;
    await chat.sendMessage(text);
  }

  function handleKeyDown(e: KeyboardEvent) {
    // Guard IME composition (CJK input) so Enter confirms the candidate instead
    // of submitting half-composed text.
    if (e.isComposing || e.keyCode === 229) return;
    if (e.key === 'Enter' && !e.shiftKey) {
      e.preventDefault();
      sendMessage();
    }
  }

  function handleWindowKeyDown(e: KeyboardEvent) {
    // Guard IME composition so Escape dismissing a CJK candidate popup never
    // cancels an active AI stream.
    if (e.isComposing || e.keyCode === 229) return;
    if (e.key === 'Escape' && isStreaming.value && !clearDialogOpen && !anyOverlayOpen()) {
      e.preventDefault();
      chat.cancel();
    }
  }

  let clearDialogOpen = $state(false);

  /** Clear and start over. Any attached or in-progress OCR files make it
   *  destructive — OCR time is lost — so confirm whenever any exist. */
  function requestClear() {
    if (isStreaming.value) return;
    if (chat.ocr.ocrFiles.length > 0) {
      clearDialogOpen = true;
    } else {
      chat.clear();
    }
  }

  const sendButtonTitle = $derived(
    sendBlockedByOcr
      ? 'Waiting for document extraction to finish'
      : sendBlockedByLimit
        ? 'Attached documents exceed the 5 MB limit'
        : 'Send message',
  );
</script>

<svelte:window onkeydown={handleWindowKeyDown} />

<div class="chat-tab">
  {#if chat.messages.length > 0 || chat.ocr.ocrFiles.length > 0}
    <div class="chat-header">
      <span class="chat-header-label">Chat</span>
      <button
        type="button"
        class="clear-btn"
        onclick={requestClear}
        disabled={isStreaming.value}
        title={isStreaming.value
          ? 'Wait for the reply to finish'
          : 'Clear the conversation and attached documents'}
      >
        New chat
      </button>
    </div>
  {/if}

  <div
    class="messages-area"
    role="log"
    aria-label="Chat messages"
    aria-busy={chat.isStreaming}
    bind:this={messagesEl}
    onscroll={onScroll}
  >
    {#if chat.messages.length === 0}
      <div class="welcome">
        <div class="welcome-icon" aria-hidden="true">💬</div>
        <h2>Medical AI Chat</h2>
        <p>
          Drop or attach documents (PDF, DOCX, scans) to ask questions about them, or just chat.
          Nothing is synced or exported — conversations and documents stay in memory for this
          session until you clear the chat or restart the app.
        </p>
      </div>
    {:else}
      {#each chat.messages as msg (msg.id)}
        <ChatMessage message={msg} />
      {/each}

      {#if isStreaming.value}
        <div class="streaming-indicator" role="status" aria-live="polite">
          <span class="dot" aria-hidden="true"></span>
          <span class="dot" aria-hidden="true"></span>
          <span class="dot" aria-hidden="true"></span>
          {#if chat.streamStatus === 'indexing' && chat.indexingProgress}
            <span class="stream-status-text">
              Indexing chart ({chat.indexingProgress.done}/{chat.indexingProgress.total})…
            </span>
          {:else if chat.streamStatus === 'indexing'}
            <span class="stream-status-text">Indexing chart…</span>
          {:else if chat.streamStatus === 'thinking'}
            <span class="stream-status-text">Thinking…</span>
          {:else if chat.streamStatus === 'waiting'}
            <span class="stream-status-text">{chat.waitingMessage ?? 'Waiting for local AI server…'}</span>
          {:else}
            <span class="sr-only">Generating response…</span>
          {/if}
        </div>
      {/if}
    {/if}
  </div>

  <div class="documents-area">
    <OcrDropZone
      ocrFiles={chat.ocr.ocrFiles}
      ocrText={chat.ocrTextDisplay}
      ocrLoading={chat.ocr.ocrLoading}
      disabled={isStreaming.value}
      onOcrFilesSelected={(paths) => chat.handleOcrFilesSelected(paths)}
      onOcrTextChange={(text) => chat.handleOcrTextChange(text)}
      onRemoveOcrFile={(id) => chat.removeDocument(id)}
    />
    {#if chat.documents.length > 0}
      <div class="doc-summary" class:over-budget={chat.isOverDocumentLimit}>
        {#each chat.documents as d (d.id)}
          <span class="doc-line">
            • {d.name} (~{estimateTokens(utf8ByteLength(d.content)).toLocaleString()} tokens)
          </span>
        {/each}
        <span class="doc-total">
          {chat.documents.length}
          {chat.documents.length === 1 ? 'document' : 'documents'} · ~{chat.documentsTokenEstimate.toLocaleString()}
          / {CHAT_DOC_BUDGET_TOKENS.toLocaleString()} tokens
        </span>
        {#if chat.isOverDocumentLimit}
          <span class="doc-limit-warning" role="alert">
            Attached documents exceed the 5 MB chart-review limit. Remove some files before sending.
          </span>
        {:else if chat.chartReviewMode}
          <span class="doc-mode" role="status">
            Chart review mode — too large to include whole; answers draw on the most relevant
            excerpts of your documents. The first question may take a couple of minutes while the
            documents are indexed.
          </span>
        {/if}
        {#if chat.bm25OnlyMode && chat.chartReviewMode && !chat.isOverDocumentLimit}
          <span class="doc-bm25-hint" role="status">
            Using keyword search (semantic embeddings unavailable).
          </span>
        {/if}
      </div>
    {/if}
  </div>

  <div class="input-area">
    <textarea
      class="chat-input"
      aria-label="Chat message"
      placeholder="Type a message... (Enter to send, Shift+Enter for newline)"
      rows={3}
      bind:value={input}
      onkeydown={handleKeyDown}></textarea>
    {#if isStreaming.value}
      <button
        type="button"
        class="stop-btn"
        onclick={() => chat.cancel()}
        title="Stop generating (Esc)"
      >
        Stop
      </button>
    {:else}
      <button
        type="button"
        class="send-btn"
        onclick={sendMessage}
        disabled={!canSend}
        title={sendButtonTitle}
      >
        {sendBlockedByOcr ? 'Extracting…' : 'Send'}
      </button>
    {/if}
  </div>
</div>

<ConfirmDialog
  open={clearDialogOpen}
  title="Clear this chat?"
  message="This removes the conversation and its attached documents. OCR'd text cannot be recovered — you would have to drop and re-OCR the files."
  confirmLabel="Clear chat"
  cancelLabel="Keep"
  danger
  onConfirm={() => {
    clearDialogOpen = false;
    chat.clear();
  }}
  onCancel={() => (clearDialogOpen = false)}
/>

<style>
  .chat-tab {
    flex: 1;
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }

  .chat-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 6px 16px;
    border-bottom: 1px solid var(--border);
  }

  .chat-header-label {
    font-size: 12px;
    font-weight: 600;
    color: var(--text-secondary);
  }

  .clear-btn {
    font-size: 12px;
    padding: 4px 12px;
    color: var(--text-secondary);
    background-color: var(--bg-hover);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    cursor: pointer;
  }

  .clear-btn:hover:not(:disabled) {
    background-color: var(--bg-primary);
  }

  .clear-btn:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  .messages-area {
    flex: 1;
    overflow-y: auto;
    padding: 12px 0;
  }

  .documents-area {
    padding: 0 16px;
    border-top: 1px solid var(--border);
  }

  .doc-summary {
    display: flex;
    flex-direction: column;
    gap: 2px;
    padding: 6px 0 8px;
    font-size: 12px;
    color: var(--text-muted);
  }

  .doc-summary.over-budget {
    margin: 4px 0 6px;
    padding: 8px 10px;
    border: 1px solid var(--danger);
    border-radius: var(--radius-sm);
    background-color: var(--danger-bg);
    color: var(--danger-text);
  }

  .doc-summary.over-budget .doc-total {
    color: var(--danger-text);
    font-weight: 600;
  }

  .doc-line {
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }

  .doc-total {
    margin-top: 2px;
    color: var(--text-secondary);
  }

  .doc-mode {
    margin-top: 4px;
    color: var(--text-secondary);
    font-style: italic;
  }

  .doc-bm25-hint {
    margin-top: 2px;
    color: var(--text-secondary);
    font-size: 11px;
  }

  .doc-limit-warning {
    margin-top: 4px;
    color: var(--danger-text);
    font-weight: 500;
  }

  .welcome {
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    height: 100%;
    text-align: center;
    padding: 40px;
    gap: 10px;
    color: var(--text-muted);
  }

  .welcome-icon {
    font-size: 48px;
    margin-bottom: 8px;
  }

  .welcome h2 {
    font-size: 20px;
    font-weight: 600;
    color: var(--text-secondary);
  }

  .welcome p {
    font-size: 13px;
    max-width: 360px;
    line-height: 1.6;
  }

  .streaming-indicator {
    display: flex;
    align-items: center;
    gap: 4px;
    padding: 8px 16px;
    margin: 4px 12px;
  }

  .stream-status-text {
    margin-left: 6px;
    font-size: 12px;
    color: var(--text-secondary);
    font-style: italic;
  }

  .dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background-color: var(--text-muted);
    animation: bounce 1.2s ease-in-out infinite;
  }

  .dot:nth-child(2) {
    animation-delay: 0.2s;
  }
  .dot:nth-child(3) {
    animation-delay: 0.4s;
  }

  @keyframes bounce {
    0%,
    80%,
    100% {
      transform: scale(0.7);
      opacity: 0.5;
    }
    40% {
      transform: scale(1);
      opacity: 1;
    }
  }

  @media (prefers-reduced-motion: reduce) {
    .dot {
      animation: none;
      opacity: 0.7;
    }
  }

  .input-area {
    display: flex;
    gap: 8px;
    padding: 12px;
    border-top: 1px solid var(--border);
    background-color: var(--bg-secondary);
    flex-shrink: 0;
  }

  .chat-input {
    flex: 1;
    resize: none;
    min-height: 0;
    font-size: 13px;
    line-height: 1.5;
    border-radius: var(--radius-md);
  }

  .send-btn,
  .stop-btn {
    align-self: flex-end;
    padding: 8px 16px;
    border-radius: var(--radius-md);
    font-size: 13px;
    font-weight: 500;
    transition: background-color 0.15s ease;
    white-space: nowrap;
  }

  .send-btn {
    background-color: var(--accent-solid);
    color: var(--text-inverse);
  }

  .send-btn:hover:not(:disabled) {
    background-color: var(--accent-solid-hover);
  }

  .send-btn:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  .stop-btn {
    background-color: var(--danger-solid);
    color: var(--text-inverse);
  }

  .stop-btn:hover {
    background-color: var(--danger-solid-hover);
  }
</style>
