<script lang="ts">
  import { onDestroy } from 'svelte';
  import type { ChatMessage } from '../types';
  import { formatTimestamp } from '../utils/format';
  import { copyWithStatus, type CopyStatus } from '../utils/clipboard';
  import SafeMarkdown from './SafeMarkdown.svelte';

  type ChatMessageProp = ChatMessage & { truncated?: boolean };

  const { message }: { message: ChatMessageProp } = $props();

  const isUser = $derived(message.role === 'user');
  const roleName = $derived(isUser ? 'You' : message.agent ? message.agent : 'Assistant');
  const formattedTime = $derived(formatTimestamp(message.timestamp));

  let copyStatus = $state<CopyStatus>('idle');
  let copyFailed = $state(false);
  let copyAbort: AbortController | null = null;
  let errorResetTimer: ReturnType<typeof setTimeout> | null = null;

  onDestroy(() => {
    copyAbort?.abort();
    copyAbort = null;
    if (errorResetTimer !== null) {
      clearTimeout(errorResetTimer);
      errorResetTimer = null;
    }
  });

  async function copyResponse() {
    if (copyStatus !== 'idle') return;
    copyFailed = false;
    if (errorResetTimer !== null) {
      clearTimeout(errorResetTimer);
      errorResetTimer = null;
    }
    copyAbort?.abort();
    const controller = new AbortController();
    copyAbort = controller;

    await copyWithStatus({
      setStatus: (s) => (copyStatus = s),
      getText: () => message.content,
      signal: controller.signal,
      onError: () => {
        if (controller.signal.aborted) return;
        copyFailed = true;
        errorResetTimer = setTimeout(() => {
          if (!controller.signal.aborted) {
            copyFailed = false;
          }
          errorResetTimer = null;
        }, 3000);
      },
    });
  }
</script>

<div class="chat-message" class:user={isUser} class:assistant={!isUser}>
  <div class="bubble">
    <div class="meta">
      <span class="role">{roleName}</span>
      <span class="time">{formattedTime}</span>
      {#if !isUser && message.content}
        <button
          type="button"
          class="copy-btn"
          class:copy-failed={copyFailed}
          onclick={copyResponse}
          disabled={copyStatus !== 'idle'}
          aria-label="Copy response"
        >
          {#if copyStatus === 'copied'}Copied ✓{:else if copyStatus === 'copying'}Copying…{:else if copyFailed}Copy
            failed{:else}Copy{/if}
        </button>
        <span class="sr-only" aria-live="polite">
          {#if copyStatus === 'copied'}Response copied to clipboard{:else if copyFailed}Failed to
            copy response{/if}
        </span>
      {/if}
    </div>
    {#if isUser}
      <div class="content">{message.content}</div>
    {:else}
      <div class="content assistant-content">
        <SafeMarkdown content={message.content} />
      </div>
    {/if}

    {#if !isUser && message.truncated}
      <div class="truncated-notice" role="status">
        Response reached the length limit and may be truncated.
      </div>
    {/if}

    {#if message.tool_calls && message.tool_calls.length > 0}
      <div class="tool-calls">
        {#each message.tool_calls as tc, i (i)}
          <span class="tool-badge" title="Duration: {tc.duration_ms}ms">
            <span aria-hidden="true">⚙</span>
            {tc.tool_name}
          </span>
        {/each}
      </div>
    {/if}
  </div>
</div>

<style>
  .chat-message {
    display: flex;
    margin: 6px 12px;
  }

  .chat-message.user {
    justify-content: flex-end;
  }

  .chat-message.assistant {
    justify-content: flex-start;
  }

  .bubble {
    max-width: 75%;
    border-radius: var(--radius-md);
    padding: 10px 12px;
    font-size: 13px;
    line-height: 1.6;
  }

  .user .bubble {
    background-color: var(--accent-solid);
    color: var(--text-inverse);
    border-bottom-right-radius: 2px;
  }

  .assistant .bubble {
    background-color: var(--bg-card);
    color: var(--text-primary);
    border: 1px solid var(--border);
    border-bottom-left-radius: 2px;
  }

  .meta {
    display: flex;
    gap: 8px;
    align-items: baseline;
    margin-bottom: 4px;
  }

  .role {
    font-size: 11px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
  }

  .time {
    font-size: 10px;
  }

  .assistant .role,
  .assistant .time {
    color: var(--text-secondary);
  }

  .copy-btn {
    margin-left: auto;
    padding: 1px 8px;
    font-size: 10px;
    line-height: 1.5;
    color: var(--text-secondary);
    background: transparent;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm, 4px);
    cursor: pointer;
    transition:
      color 0.15s ease,
      border-color 0.15s ease;
  }

  .copy-btn.copy-failed {
    color: var(--danger-text);
    border-color: var(--danger);
  }

  .copy-btn:hover:not(:disabled) {
    color: var(--text-primary);
    border-color: var(--accent);
  }

  .copy-btn:disabled {
    cursor: default;
    opacity: 0.8;
  }

  .content {
    white-space: pre-wrap;
    word-break: break-word;
  }

  .assistant-content {
    white-space: normal;
  }

  .truncated-notice {
    margin-top: 8px;
    padding: 4px 8px;
    border-radius: var(--radius-sm);
    background-color: var(--warning-bg);
    color: var(--warning-text);
    font-size: 11px;
  }

  .tool-calls {
    display: flex;
    flex-wrap: wrap;
    gap: 4px;
    margin-top: 6px;
  }

  .tool-badge {
    display: inline-flex;
    align-items: center;
    gap: 3px;
    padding: 2px 7px;
    border-radius: 10px;
    font-size: 10px;
    background-color: rgba(0, 0, 0, 0.15);
    border: 1px solid rgba(255, 255, 255, 0.2);
  }

  .assistant .tool-badge {
    background-color: var(--bg-tertiary);
    border-color: var(--border);
    color: var(--text-secondary);
  }
</style>
