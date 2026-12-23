import { invoke } from '@tauri-apps/api/core';
import { invokeWithOfflineHandling } from './invokeWithOfflineHandling';
import type { AgentResponse } from '../types';

export interface ChatMessageInput {
  role: string;
  content: string;
}

export async function chatSend(
  messages: ChatMessageInput[],
  model?: string,
  systemPrompt?: string,
): Promise<string> {
  return invokeWithOfflineHandling(
    'chat_send',
    {
      messages,
      model: model ?? null,
      systemPrompt: systemPrompt ?? null,
    },
    { recordingSaved: false },
  );
}

/** A document attached to the chat conversation (OCR'd on the frontend). */
export interface ChatDocument {
  name: string;
  content: string;
}

export interface ChatStreamOptions {
  model?: string;
  systemPrompt?: string;
  /** Attached documents; the backend appends them to the system prompt. */
  documents?: ChatDocument[];
  /** Caller-generated stream id, echoed in every chat event payload so the
   * store can discard events from a previous, still-draining stream. */
  streamId?: string;
  /** Optional abort signal to cancel pending offline-dialog retries. */
  signal?: AbortSignal;
  /** Pause stream safety timeout while EndpointOfflineDialog awaits user input. */
  onOfflineWaitStart?: () => void;
  /** Resume stream safety timeout after EndpointOfflineDialog resolves. */
  onOfflineWaitEnd?: () => void;
}

export async function chatStream(
  messages: ChatMessageInput[],
  opts: ChatStreamOptions = {},
): Promise<void> {
  return invokeWithOfflineHandling(
    'chat_stream',
    {
      messages,
      model: opts.model ?? null,
      systemPrompt: opts.systemPrompt ?? null,
      documents: opts.documents && opts.documents.length > 0 ? opts.documents : null,
      streamId: opts.streamId ?? null,
    },
    {
      recordingSaved: false,
      signal: opts.signal,
      onOfflineWaitStart: opts.onOfflineWaitStart,
      onOfflineWaitEnd: opts.onOfflineWaitEnd,
    },
  );
}

/** Cancel the active chat stream (scoped to `streamId` when provided). */
export async function chatCancelStream(streamId?: string | null): Promise<void> {
  return invoke('chat_cancel_stream', { streamId: streamId ?? null });
}

/** Drop the backend's conversation document index (chart-review mode). */
export async function chatClearDocuments(): Promise<void> {
  return invoke('chat_clear_documents');
}

export async function chatWithAgent(
  message: string,
  agentName: string,
  conversationHistory?: ChatMessageInput[],
): Promise<AgentResponse> {
  return invokeWithOfflineHandling(
    'chat_with_agent',
    {
      message,
      agentName,
      conversationHistory: conversationHistory ?? null,
    },
    { recordingSaved: false },
  );
}

export async function listAiProviders(): Promise<string[]> {
  return invoke('list_ai_providers');
}

export async function setActiveProvider(name: string): Promise<boolean> {
  return invoke('set_active_provider', { name });
}

export async function reinitProviders(): Promise<string[]> {
  return invoke('reinit_providers');
}

/** Server-reported AI model entry (mirrors `crates/core/src/types/ai.rs::ModelInfo`). */
export interface ModelInfo {
  id: string;
  name: string;
  provider: string;
}

export async function listModels(providerName?: string): Promise<ModelInfo[]> {
  return invoke('list_models', { providerName: providerName ?? null });
}
