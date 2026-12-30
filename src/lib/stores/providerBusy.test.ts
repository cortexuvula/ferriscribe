import { beforeEach, describe, expect, it } from 'vitest';
import { providerBusy } from './providerBusy.svelte';

beforeEach(() => providerBusy.reset());

describe('session provider busy hints', () => {
  it('records counts and latest kind per normalized provider without cross-contamination', () => {
    expect(providerBusy.hasHint('ollama')).toBe(false);
    providerBusy.recordBusy(' Ollama ', 'busy_retry');
    providerBusy.recordBusy('OLLAMA', 'slow_start');
    providerBusy.recordBusy(' oMLX ', 'header_timeout');

    expect(providerBusy.entries).toEqual([
      { provider: 'ollama', kind: 'slow_start', count: 2, dismissed: false },
      { provider: 'omlx', kind: 'header_timeout', count: 1, dismissed: false },
    ]);
    expect(providerBusy.hasHint(' OLLAMA ')).toBe(true);
    expect(providerBusy.hasHint('oMLX')).toBe(true);
    expect(providerBusy.hasHint('lmstudio')).toBe(false);
  });

  it('keeps dismissal for the session even when more busy events arrive, and reset clears it', () => {
    providerBusy.recordBusy('ollama', 'busy_retry');
    providerBusy.recordBusy('omlx', 'slow_start');
    providerBusy.dismiss(' OLLAMA ');
    providerBusy.recordBusy('Ollama', 'header_timeout');
    expect(providerBusy.hasHint('ollama')).toBe(false);
    expect(providerBusy.entries[0].count).toBe(2);
    expect(providerBusy.hasHint('omlx')).toBe(true);
    providerBusy.dismiss('unknown');
    expect(providerBusy.entries).toHaveLength(2);

    providerBusy.reset();
    expect(providerBusy.entries).toEqual([]);
    expect(providerBusy.hasHint('omlx')).toBe(false);
    providerBusy.recordBusy('ollama', 'busy_retry');
    expect(providerBusy.hasHint('ollama')).toBe(true);
    expect(providerBusy.entries[0].count).toBe(1);
  });

});
