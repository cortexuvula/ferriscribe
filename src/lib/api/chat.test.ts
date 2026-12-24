import { describe, it, expect, vi, beforeEach } from 'vitest';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));

import { invoke } from '@tauri-apps/api/core';
import { endpointOfflineStore } from '../stores/endpointOffline.svelte';
import { OfflineCancelled, type EndpointOfflinePayload } from './invokeWithOfflineHandling';
import {
  chatSend,
  chatStream,
  chatCancelStream,
  chatClearDocuments,
  chatWithAgent,
  listAiProviders,
  setActiveProvider,
  reinitProviders,
  listModels,
} from './chat';

const invokeMock = vi.mocked(invoke);

function offlineErr(): EndpointOfflinePayload {
  return {
    kind: 'EndpointOffline',
    service: 'AiProvider',
    endpoint: 'http://localhost:11434',
    reason: 'ConnectionRefused',
    provider_name: 'Ollama',
    message: 'offline',
  };
}

beforeEach(() => {
  invokeMock.mockReset();
  invokeMock.mockResolvedValue(undefined);
  endpointOfflineStore.close();
});

const msgs = [{ role: 'user', content: 'hello' }];

describe('chat api', () => {
  it('chatSend null-coalesces optional fields when omitted', async () => {
    await chatSend(msgs);
    expect(invokeMock).toHaveBeenCalledWith('chat_send', {
      messages: msgs,
      model: null,
      systemPrompt: null,
    });
  });

  it('chatSend forwards model and systemPrompt when provided', async () => {
    await chatSend(msgs, 'gpt-X', 'be brief');
    expect(invokeMock).toHaveBeenCalledWith('chat_send', {
      messages: msgs,
      model: 'gpt-X',
      systemPrompt: 'be brief',
    });
  });

  it('chatStream invokes chat_stream with the same shape and null-coalesces optionals', async () => {
    await chatStream(msgs, { model: 'm', systemPrompt: 's', streamId: 'stream-42' });
    expect(invokeMock).toHaveBeenCalledWith('chat_stream', {
      messages: msgs,
      model: 'm',
      systemPrompt: 's',
      documents: null,
      streamId: 'stream-42',
    });
    invokeMock.mockReset();
    await chatStream(msgs);
    expect(invokeMock).toHaveBeenCalledWith('chat_stream', {
      messages: msgs,
      model: null,
      systemPrompt: null,
      documents: null,
      streamId: null,
    });
  });

  it('chatStream forwards documents when present, null when the array is empty', async () => {
    const docs = [{ name: 'consult.pdf', content: 'text' }];
    await chatStream(msgs, { documents: docs });
    expect(invokeMock).toHaveBeenCalledWith('chat_stream', {
      messages: msgs,
      model: null,
      systemPrompt: null,
      documents: docs,
      streamId: null,
    });
    invokeMock.mockReset();
    await chatStream(msgs, { documents: [] });
    expect(invokeMock).toHaveBeenCalledWith('chat_stream', {
      messages: msgs,
      model: null,
      systemPrompt: null,
      documents: null,
      streamId: null,
    });
  });

  it('chatCancelStream invokes chat_cancel_stream with streamId or null', async () => {
    await chatCancelStream('stream-9');
    expect(invokeMock).toHaveBeenCalledWith('chat_cancel_stream', { streamId: 'stream-9' });
    invokeMock.mockReset();
    await chatCancelStream();
    expect(invokeMock).toHaveBeenCalledWith('chat_cancel_stream', { streamId: null });
  });

  it('chatClearDocuments invokes chat_clear_documents', async () => {
    await chatClearDocuments();
    expect(invokeMock).toHaveBeenCalledWith('chat_clear_documents');
  });

  it('chatWithAgent passes message + agentName + history, null-coalesces history when omitted', async () => {
    await chatWithAgent('hi', 'soap-agent', msgs);
    expect(invokeMock).toHaveBeenCalledWith('chat_with_agent', {
      message: 'hi',
      agentName: 'soap-agent',
      conversationHistory: msgs,
    });
    invokeMock.mockReset();
    await chatWithAgent('hi', 'soap-agent');
    expect(invokeMock).toHaveBeenCalledWith('chat_with_agent', {
      message: 'hi',
      agentName: 'soap-agent',
      conversationHistory: null,
    });
  });

  it('passes recordingSaved: false on EndpointOffline for chatSend, chatStream, and chatWithAgent', async () => {
    for (const call of [
      () => chatSend(msgs),
      () => chatStream(msgs, { streamId: 's1' }),
      () => chatWithAgent('hi', 'chat', msgs),
    ]) {
      invokeMock.mockRejectedValueOnce(offlineErr());
      const pending = call();
      await new Promise((r) => setTimeout(r, 0));
      expect(endpointOfflineStore.state?.recordingSaved).toBe(false);
      endpointOfflineStore._resolve('cancel');
      await expect(pending).rejects.toBeInstanceOf(OfflineCancelled);
    }
  });

  it('listAiProviders / reinitProviders invoke without args', async () => {
    await listAiProviders();
    await reinitProviders();
    expect(invokeMock).toHaveBeenNthCalledWith(1, 'list_ai_providers');
    expect(invokeMock).toHaveBeenNthCalledWith(2, 'reinit_providers');
  });

  it('setActiveProvider passes name', async () => {
    await setActiveProvider('ollama');
    expect(invokeMock).toHaveBeenCalledWith('set_active_provider', { name: 'ollama' });
  });

  it('listModels null-coalesces providerName when omitted', async () => {
    await listModels();
    expect(invokeMock).toHaveBeenCalledWith('list_models', { providerName: null });
    invokeMock.mockReset();
    await listModels('ollama');
    expect(invokeMock).toHaveBeenCalledWith('list_models', { providerName: 'ollama' });
  });
});
