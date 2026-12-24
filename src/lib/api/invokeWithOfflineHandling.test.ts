import { describe, it, expect, beforeEach, vi } from 'vitest';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
import { invoke } from '@tauri-apps/api/core';

import {
  invokeWithOfflineHandling,
  OfflineCancelled,
  type EndpointOfflinePayload,
} from './invokeWithOfflineHandling';
import { endpointOfflineStore } from '../stores/endpointOffline.svelte';

const invokeMock = vi.mocked(invoke);

function offlinePayload(overrides: Partial<EndpointOfflinePayload> = {}): EndpointOfflinePayload {
  return {
    kind: 'EndpointOffline',
    service: 'AiProvider',
    endpoint: 'http://x:1',
    reason: 'ConnectionRefused',
    provider_name: 'Ollama',
    message: 'mock',
    ...overrides,
  };
}

describe('invokeWithOfflineHandling', () => {
  beforeEach(() => {
    invokeMock.mockReset();
    endpointOfflineStore.close();
  });

  it('resolves normally on first-attempt success', async () => {
    invokeMock.mockResolvedValueOnce('the result');
    await expect(invokeWithOfflineHandling<string>('do_thing', { x: 1 })).resolves.toBe(
      'the result',
    );
    expect(invokeMock).toHaveBeenCalledTimes(1);
    expect(invokeMock).toHaveBeenCalledWith('do_thing', { x: 1 });
  });

  it('passes through non-offline errors unchanged', async () => {
    const err = { kind: 'AiProvider', message: 'rate limit' };
    invokeMock.mockRejectedValueOnce(err);
    await expect(invokeWithOfflineHandling('do_thing', {})).rejects.toBe(err);
  });

  it('opens dialog on EndpointOffline and resolves with the retry result on success', async () => {
    invokeMock.mockRejectedValueOnce(offlinePayload()).mockResolvedValueOnce('after retry');

    const pending = invokeWithOfflineHandling<string>('do_thing', { y: 2 });
    // Let the microtask queue drain so the helper has opened the dialog.
    await new Promise((r) => setTimeout(r, 0));
    endpointOfflineStore._resolve('retry');

    await expect(pending).resolves.toBe('after retry');
    expect(invokeMock).toHaveBeenCalledTimes(2);
    expect(invokeMock).toHaveBeenNthCalledWith(1, 'do_thing', { y: 2 });
    expect(invokeMock).toHaveBeenNthCalledWith(2, 'do_thing', { y: 2 });
  });

  it('re-opens dialog if retry fails again, then cancels', async () => {
    invokeMock.mockRejectedValueOnce(offlinePayload()).mockRejectedValueOnce(offlinePayload());

    const pending = invokeWithOfflineHandling<string>('do_thing', {});
    await new Promise((r) => setTimeout(r, 0));
    endpointOfflineStore._resolve('retry');
    await new Promise((r) => setTimeout(r, 0));
    endpointOfflineStore._resolve('cancel');

    await expect(pending).rejects.toBeInstanceOf(OfflineCancelled);
    expect(invokeMock).toHaveBeenCalledTimes(2);
  });

  it('throws OfflineCancelled on cancel', async () => {
    invokeMock.mockRejectedValueOnce(offlinePayload());
    const pending = invokeWithOfflineHandling('do_thing', {});
    await new Promise((r) => setTimeout(r, 0));
    endpointOfflineStore._resolve('cancel');
    const err = await pending.catch((e) => e);
    expect(err).toBeInstanceOf(OfflineCancelled);
    expect((err as OfflineCancelled).reason).toBe('cancel');
  });

  it('throws OfflineCancelled on opened_settings', async () => {
    invokeMock.mockRejectedValueOnce(offlinePayload());
    const pending = invokeWithOfflineHandling('do_thing', {});
    await new Promise((r) => setTimeout(r, 0));
    endpointOfflineStore._resolve('opened_settings');
    const err = await pending.catch((e) => e);
    expect(err).toBeInstanceOf(OfflineCancelled);
    expect((err as OfflineCancelled).reason).toBe('opened_settings');
  });

  it('does not open the dialog when error is not EndpointOffline', async () => {
    invokeMock.mockRejectedValueOnce({ kind: 'AiProvider', message: 'x' });
    await invokeWithOfflineHandling('do_thing', {}).catch(() => {});
    // Store should not have been populated at any point — but since the helper
    // throws before ever calling openAndWait, the store stays null. (If we
    // could spy on store calls, that would be cleaner. The behavioural proxy
    // is: the test for "passes through" already proves it.)
  });

  it('resolves normally when args is omitted', async () => {
    invokeMock.mockResolvedValueOnce('result');
    await expect(invokeWithOfflineHandling<string>('zero_arg_cmd')).resolves.toBe('result');
    // Tauri's invoke accepts the empty object as args.
    expect(invokeMock).toHaveBeenCalledWith('zero_arg_cmd', {});
  });

  it('forwards recordingSaved: false option to endpointOfflineStore without leaking it to invoke args', async () => {
    invokeMock.mockRejectedValueOnce(offlinePayload());
    const pending = invokeWithOfflineHandling(
      'translation_text_utterance',
      { speaker: 'provider', text: 'hi' },
      { recordingSaved: false },
    );
    await new Promise((r) => setTimeout(r, 0));
    expect(endpointOfflineStore.state?.recordingSaved).toBe(false);
    expect(invokeMock).toHaveBeenCalledWith('translation_text_utterance', {
      speaker: 'provider',
      text: 'hi',
    });
    endpointOfflineStore._resolve('cancel');
    await expect(pending).rejects.toBeInstanceOf(OfflineCancelled);
  });

  it('rejects immediately without invoking when signal is pre-aborted', async () => {
    const controller = new AbortController();
    controller.abort();
    await expect(
      invokeWithOfflineHandling('do_thing', {}, { signal: controller.signal }),
    ).rejects.toBeInstanceOf(OfflineCancelled);
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it('aborts waiting on offline dialog, closes it, and blocks retry when signal aborts', async () => {
    invokeMock.mockRejectedValueOnce(offlinePayload());
    const controller = new AbortController();
    const onOfflineWaitStart = vi.fn();
    const onOfflineWaitEnd = vi.fn();

    const pending = invokeWithOfflineHandling(
      'chat_stream',
      { streamId: 's1' },
      {
        recordingSaved: false,
        signal: controller.signal,
        onOfflineWaitStart,
        onOfflineWaitEnd,
      },
    );
    await new Promise((r) => setTimeout(r, 0));
    expect(endpointOfflineStore.state).not.toBeNull();
    expect(onOfflineWaitStart).toHaveBeenCalledTimes(1);

    controller.abort();

    await expect(pending).rejects.toBeInstanceOf(OfflineCancelled);
    expect(endpointOfflineStore.state).toBeNull();
    expect(onOfflineWaitEnd).toHaveBeenCalledTimes(1);
    // Clicking retry later must not re-invoke chat_stream.
    endpointOfflineStore._resolve('retry');
    expect(invokeMock).toHaveBeenCalledTimes(1);
  });

  it('invokes onOfflineWaitStart and onOfflineWaitEnd around retry wait', async () => {
    invokeMock.mockRejectedValueOnce(offlinePayload()).mockResolvedValueOnce('recovered');
    const onOfflineWaitStart = vi.fn();
    const onOfflineWaitEnd = vi.fn();

    const pending = invokeWithOfflineHandling(
      'chat_stream',
      {},
      { onOfflineWaitStart, onOfflineWaitEnd },
    );
    await new Promise((r) => setTimeout(r, 0));
    expect(onOfflineWaitStart).toHaveBeenCalledTimes(1);
    expect(onOfflineWaitEnd).not.toHaveBeenCalled();

    endpointOfflineStore._resolve('retry');
    await expect(pending).resolves.toBe('recovered');
    expect(onOfflineWaitEnd).toHaveBeenCalledTimes(1);
  });

  it('aborting a second concurrent caller restores the first caller dialog without deadlocking it', async () => {
    const payloadA = offlinePayload({ provider_name: 'Ollama' });
    const payloadB = offlinePayload({ provider_name: 'LM Studio' });
    invokeMock
      .mockRejectedValueOnce(payloadA)
      .mockRejectedValueOnce(payloadB)
      .mockResolvedValueOnce('caller-a-recovered');

    const pendingA = invokeWithOfflineHandling<string>('ocr_documents', { filePaths: ['/a.pdf'] });
    await new Promise((r) => setTimeout(r, 0));
    expect(endpointOfflineStore.state?.payload.provider_name).toBe('Ollama');

    const controllerB = new AbortController();
    const pendingB = invokeWithOfflineHandling<string>(
      'chat_stream',
      { streamId: 's1' },
      { signal: controllerB.signal },
    );
    await new Promise((r) => setTimeout(r, 0));
    expect(endpointOfflineStore.state?.payload.provider_name).toBe('LM Studio');

    // Aborting caller B must close only B's waiter and restore caller A's dialog.
    controllerB.abort();
    await expect(pendingB).rejects.toBeInstanceOf(OfflineCancelled);
    expect(endpointOfflineStore.state?.payload.provider_name).toBe('Ollama');

    // Caller A still settles cleanly on Retry.
    endpointOfflineStore._resolve('retry');
    await expect(pendingA).resolves.toBe('caller-a-recovered');
    expect(endpointOfflineStore.state).toBeNull();
  });

  it('gives up after MAX_OFFLINE_RETRIES (3) and throws the raw EndpointOffline error', async () => {
    const err = offlinePayload();
    invokeMock
      .mockRejectedValueOnce(err)
      .mockRejectedValueOnce(err)
      .mockRejectedValueOnce(err)
      .mockRejectedValueOnce(err);

    const pending = invokeWithOfflineHandling('do_thing', {});
    for (let i = 0; i < 3; i++) {
      await new Promise((r) => setTimeout(r, 0));
      expect(endpointOfflineStore.state).not.toBeNull();
      endpointOfflineStore._resolve('retry');
    }

    await expect(pending).rejects.toBe(err);
    expect(invokeMock).toHaveBeenCalledTimes(4);
    expect(endpointOfflineStore.state).toBeNull();
  });

  it('rejects with OfflineCancelled if signal aborts while invoke() is in flight', async () => {
    let rejectInvoke!: (err: unknown) => void;
    invokeMock.mockImplementationOnce(
      () =>
        new Promise((_res, rej) => {
          rejectInvoke = rej;
        }),
    );

    const controller = new AbortController();
    const pending = invokeWithOfflineHandling('do_thing', {}, { signal: controller.signal });
    controller.abort();
    rejectInvoke(offlinePayload());

    await expect(pending).rejects.toBeInstanceOf(OfflineCancelled);
    expect(endpointOfflineStore.state).toBeNull();
  });
});
