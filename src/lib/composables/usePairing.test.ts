// @vitest-environment jsdom
import { describe, it, expect, beforeEach, vi } from 'vitest';
import { usePairing, friendlyName, bestFrom, type Discovered } from './usePairing.svelte';

// ── Mocks ───────────────────────────────────────────────────────────────────

const mockInvoke = vi.fn();
const mockSuggestedLabel = vi.fn();
const mockSettingsLoad = vi.fn();
const mockRemoteAiRefresh = vi.fn();

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args),
}));

vi.mock('../api/sharing', () => ({
  suggestedClientLabel: () => mockSuggestedLabel(),
}));

vi.mock('../stores/settings.svelte', () => ({
  settings: { load: () => mockSettingsLoad() },
}));

vi.mock('../stores/remoteAi.svelte', () => ({
  remoteAi: { refresh: () => mockRemoteAiRefresh() },
}));

// ── Fixtures ────────────────────────────────────────────────────────────────

function makeDiscovered(overrides: Partial<Discovered> = {}): Discovered {
  return {
    instance_name: 'Clinic Server._ferriscribe._tcp.local.',
    host: 'clinics-host.local',
    addresses: [],
    tailscale_addresses: [],
    ports: { ollama: null, whisper: null, lmstudio: null, omlx: null, pairing: null, vocab: null },
    version: '1',
    ...overrides,
  };
}

// ── Pure helpers ────────────────────────────────────────────────────────────

describe('friendlyName', () => {
  it('strips the mDNS suffix', () => {
    expect(
      friendlyName(makeDiscovered({ instance_name: 'Room 6 Server._ferriscribe._tcp.local.' })),
    ).toBe('Room 6 Server');
  });

  it('falls back to host, then instance name', () => {
    const d = makeDiscovered({ instance_name: 'raw-name', host: 'host.local' });
    expect(friendlyName(d)).toBe('host.local');
    expect(friendlyName(makeDiscovered({ instance_name: 'raw-name', host: '' }))).toBe('raw-name');
  });
});

describe('bestFrom', () => {
  it('prefers RFC1918 IPv4 over CGNAT, IPv6 ULA, and link-local', () => {
    expect(bestFrom([])).toBeNull();
    expect(bestFrom(['fe80::1'])).toBe('fe80::1');
    expect(
      bestFrom(['fe80::1', 'fd00::2', '100.64.0.5', '192.168.1.20', '10.0.0.4', '8.8.8.8']),
    ).toBe('192.168.1.20');
    // No RFC1918 → other IPv4 (Tailscale CGNAT / public) wins over any IPv6.
    expect(bestFrom(['fd00::2', '100.64.0.5'])).toBe('100.64.0.5');
  });
});

// ── State machine ───────────────────────────────────────────────────────────

describe('usePairing', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockSuggestedLabel.mockResolvedValue('Test MacBook');
    mockSettingsLoad.mockResolvedValue(undefined);
    mockRemoteAiRefresh.mockResolvedValue(undefined);
    mockInvoke.mockReset();
  });

  it('rescan merges mDNS and Tailscale discoveries into one deduped entry', async () => {
    const iface1 = makeDiscovered({ addresses: ['192.168.1.50'] });
    const iface2 = makeDiscovered({ addresses: ['192.168.1.51', '192.168.1.50'] });
    const tsProbe = makeDiscovered({
      addresses: [],
      tailscale_addresses: ['clinic.tail161478.ts.net'],
    });
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'discover_servers') return Promise.resolve([iface1, iface2]);
      if (cmd === 'discover_via_tailscale') return Promise.resolve([tsProbe]);
      return Promise.reject(new Error(`unexpected invoke: ${cmd}`));
    });

    const pairing = usePairing();
    await pairing.rescan();

    expect(pairing.scanning).toBe(false);
    expect(pairing.scanError).toBeNull();
    expect(pairing.deduped).toHaveLength(1);
    const merged = pairing.deduped[0]!;
    expect(merged.addresses.sort()).toEqual(['192.168.1.50', '192.168.1.51']);
    expect(merged.tailscale_addresses).toEqual(['clinic.tail161478.ts.net']);
  });

  it('rescan surfaces discovery errors via scanError while keeping results from the other channel', async () => {
    const tsProbe = makeDiscovered({ tailscale_addresses: ['clinic.tail161478.ts.net'] });
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'discover_servers') return Promise.reject(new Error('mDNS multicast blocked'));
      if (cmd === 'discover_via_tailscale') return Promise.resolve([tsProbe]);
      return Promise.resolve([]);
    });

    const pairing = usePairing();
    await pairing.rescan();

    expect(pairing.scanning).toBe(false);
    expect(pairing.scanError).toContain('mDNS multicast blocked');
    expect(pairing.deduped).toHaveLength(1);
  });

  it('pairFromUrl rejects empty, whitespace, non-FerriScribe, and malformed URLs', () => {
    const pairing = usePairing();

    for (const bad of ['', '   ', 'https://evil.example/pair?code=1']) {
      pairing.pasteUrl = bad;
      pairing.pairFromUrl();
      expect(pairing.error).toContain('Not a FerriScribe pairing URL');
    }

    // Malformed URL rejected cleanly without throwing uncaught TypeError.
    const origURL = globalThis.URL;
    class ThrowingURL {
      constructor() {
        throw new TypeError('Invalid URL');
      }
    }
    vi.stubGlobal('URL', ThrowingURL);
    try {
      pairing.pasteUrl = 'ferriscribe://pair?lan=192.168.1.9&code=123456&pp=11436&op=11435&wp=8081';
      expect(() => pairing.pairFromUrl()).not.toThrow();
      expect(pairing.error).toContain('Invalid FerriScribe pairing URL');
    } finally {
      vi.stubGlobal('URL', origURL);
    }

    expect(mockInvoke).not.toHaveBeenCalled();
  });

  it('pairFromUrl trims surrounding whitespace and normalizes empty ts="" and lan="" to null', async () => {
    mockInvoke.mockResolvedValue(undefined);
    const pairing = usePairing();

    pairing.pasteUrl =
      '  ferriscribe://pair?lan=192.168.1.9&ts=&code=123456&pp=11436&op=11435&wp=8081  ';
    pairing.pairFromUrl();
    await vi.waitFor(() => expect(pairing.busy).toBe(false));

    expect(mockInvoke).toHaveBeenCalledWith(
      'pair_with_server',
      expect.objectContaining({
        lan: '192.168.1.9',
        tailscale: null,
        code: '123456',
      }),
    );

    mockInvoke.mockClear();
    pairing.pasteUrl =
      'ferriscribe://pair?lan=&ts=clinic.ts.net&code=654321&pp=11436&op=11435&wp=8081';
    pairing.pairFromUrl();
    await vi.waitFor(() => expect(pairing.busy).toBe(false));

    expect(mockInvoke).toHaveBeenCalledWith(
      'pair_with_server',
      expect.objectContaining({
        lan: null,
        tailscale: 'clinic.ts.net',
        code: '654321',
      }),
    );
  });

  it('pairFromUrl rejects missing/empty code and out-of-range or malformed ports', () => {
    const pairing = usePairing();

    pairing.pasteUrl = 'ferriscribe://pair?lan=192.168.1.9&pp=11436&op=11435&wp=8081';
    pairing.pairFromUrl();
    expect(pairing.error).toContain('missing a pairing code');

    pairing.pasteUrl = 'ferriscribe://pair?lan=192.168.1.9&code=   &pp=11436&op=11435&wp=8081';
    pairing.pairFromUrl();
    expect(pairing.error).toContain('missing a pairing code');

    const badPortUrls = [
      'ferriscribe://pair?lan=192.168.1.9&code=123456&pp=0&op=11435&wp=8081',
      'ferriscribe://pair?lan=192.168.1.9&code=123456&pp=70000&op=11435&wp=8081',
      'ferriscribe://pair?lan=192.168.1.9&code=123456&pp=11436abc&op=11435&wp=8081',
      'ferriscribe://pair?lan=192.168.1.9&code=123456&pp=11436&op=0&wp=8081',
      'ferriscribe://pair?lan=192.168.1.9&code=123456&pp=11436&op=11435&wp=99999',
      'ferriscribe://pair?lan=192.168.1.9&code=123456&pp=11436&op=11435&wp=8081&lp=0',
      'ferriscribe://pair?lan=192.168.1.9&code=123456&pp=11436&op=11435&wp=8081&mp=70000',
      'ferriscribe://pair?lan=192.168.1.9&code=123456&pp=11436&op=11435&wp=8081&vp=abc',
      'ferriscribe://pair?lan=192.168.1.9&code=123456&pp=11436&op=11435&wp=8081&lp=',
    ];
    for (const url of badPortUrls) {
      pairing.error = null;
      pairing.pasteUrl = url;
      pairing.pairFromUrl();
      expect(pairing.error, `expected error for ${url}`).toBeTruthy();
    }

    // Both lan and ts empty.
    pairing.pasteUrl = 'ferriscribe://pair?lan=&ts=&code=123456&pp=11436&op=11435&wp=8081';
    pairing.pairFromUrl();
    expect(pairing.error).toContain('No reachable address');

    expect(mockInvoke).not.toHaveBeenCalled();
  });

  it('pairFromUrl pairs with parsed ports and fires onPaired', async () => {
    mockInvoke.mockResolvedValue(undefined);
    const onPaired = vi.fn();
    const pairing = usePairing(onPaired);

    pairing.pasteUrl =
      'ferriscribe://pair?lan=192.168.1.9&ts=clinic.ts.net&code=123456&pp=11436&op=11435&wp=8081&vp=9000';
    pairing.pairFromUrl();
    await vi.waitFor(() => expect(pairing.busy).toBe(false));

    expect(mockInvoke).toHaveBeenCalledWith('pair_with_server', {
      lan: '192.168.1.9',
      tailscale: 'clinic.ts.net',
      ports: { ollama: 11435, whisper: 8081, pairing: 11436, lmstudio: null, omlx: null, vocab: 9000 },
      code: '123456',
      label: 'Test MacBook',
    });
    expect(mockSettingsLoad).toHaveBeenCalled();
    expect(mockRemoteAiRefresh).toHaveBeenCalled();
    expect(onPaired).toHaveBeenCalled();
    expect(pairing.error).toBeNull();
  });

  it('pairFromUrl parses the oMLX proxy port (mp param)', async () => {
    mockInvoke.mockResolvedValue(undefined);
    const onPaired = vi.fn();
    const pairing = usePairing(onPaired);

    pairing.pasteUrl =
      'ferriscribe://pair?lan=192.168.1.9&code=123456&pp=11436&op=11435&wp=8081&mp=8001&lp=1235';
    pairing.pairFromUrl();
    await vi.waitFor(() => expect(pairing.busy).toBe(false));

    expect(mockInvoke).toHaveBeenCalledWith(
      'pair_with_server',
      expect.objectContaining({
        ports: { ollama: 11435, whisper: 8081, pairing: 11436, lmstudio: 1235, omlx: 8001, vocab: null },
      }),
    );
  });

  it('pairDiscovered with explicit code routes addresses into lan/tailscale slots without calling window.prompt', async () => {
    const promptSpy = vi.fn();
    vi.stubGlobal('prompt', promptSpy);
    mockInvoke.mockResolvedValue(undefined);
    const pairing = usePairing();

    try {
      pairing.pairDiscovered(
        makeDiscovered({
          addresses: ['192.168.1.60', 'fe80::1'],
          tailscale_addresses: ['server.tail161478.ts.net'],
          ports: { ollama: null, whisper: null, lmstudio: null, omlx: null, pairing: null, vocab: null },
        }),
        '654321',
      );
      await vi.waitFor(() => expect(pairing.busy).toBe(false));

      expect(promptSpy).not.toHaveBeenCalled();
      expect(mockInvoke).toHaveBeenCalledWith(
        'pair_with_server',
        expect.objectContaining({
          lan: '192.168.1.60',
          tailscale: 'server.tail161478.ts.net',
          ports: {
            ollama: 11435,
            whisper: 8081,
            pairing: 11436,
            lmstudio: null,
            omlx: null,
            vocab: null,
          },
          code: '654321',
        }),
      );
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it('inline PIN flow (startDiscoveredPin / submitDiscoveredPin / cancelDiscoveredPin) never uses window.prompt', async () => {
    const promptSpy = vi.fn();
    vi.stubGlobal('prompt', promptSpy);
    mockInvoke.mockResolvedValue(undefined);
    const onPaired = vi.fn();
    const pairing = usePairing(onPaired);

    const server = makeDiscovered({ addresses: ['192.168.1.77'] });

    try {
      // Calling pairDiscovered without code opens inline PIN state instead of prompt().
      pairing.pairDiscovered(server);
      expect(promptSpy).not.toHaveBeenCalled();
      expect(pairing.pendingDiscovered).toEqual(server);

      // Submitting empty PIN sets a clear validation error.
      pairing.submitDiscoveredPin();
      expect(pairing.error).toContain('6-digit code');
      expect(mockInvoke).not.toHaveBeenCalled();

      // Cancel clears state.
      pairing.cancelDiscoveredPin();
      expect(pairing.pendingDiscovered).toBeNull();
      expect(pairing.pinCode).toBe('');
      expect(pairing.error).toBeNull();

      // Full inline PIN flow succeeds and resets pendingDiscovered.
      pairing.startDiscoveredPin(server);
      pairing.pinCode = ' 987654 ';
      pairing.submitDiscoveredPin();
      await vi.waitFor(() => expect(pairing.busy).toBe(false));

      expect(mockInvoke).toHaveBeenCalledWith(
        'pair_with_server',
        expect.objectContaining({ lan: '192.168.1.77', code: '987654' }),
      );
      expect(pairing.pendingDiscovered).toBeNull();
      expect(pairing.pinCode).toBe('');
      expect(onPaired).toHaveBeenCalledOnce();
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it('guards concurrent pairManual calls while busy', async () => {
    let resolvePair: (() => void) | undefined;
    mockInvoke.mockImplementation(
      () => new Promise<void>((resolve) => { resolvePair = resolve; }),
    );
    const pairing = usePairing();
    const ports = { ollama: 11435, whisper: 8081, pairing: 11436, lmstudio: null, omlx: null, vocab: null };

    const first = pairing.pairManual('192.168.1.9', null, ports, '111111');
    const second = pairing.pairManual('192.168.1.9', null, ports, '222222');

    expect(pairing.busy).toBe(true);
    await vi.waitFor(() => expect(mockInvoke).toHaveBeenCalledTimes(1));

    resolvePair?.();
    await Promise.all([first, second]);

    expect(mockInvoke).toHaveBeenCalledTimes(1);
    expect(pairing.busy).toBe(false);
  });

  it('surfaces pair_with_server errors and handles missing label fallback failure', async () => {
    mockSuggestedLabel.mockRejectedValueOnce(new Error('no hostname'));
    const pairing = usePairing();
    const ports = { ollama: 11435, whisper: 8081, pairing: 11436, lmstudio: null, omlx: null, vocab: null };

    await pairing.pairManual('192.168.1.9', null, ports, '123456');
    expect(pairing.error).toContain('enter a label');
    expect(mockInvoke).not.toHaveBeenCalled();

    pairing.label = 'Exam Room 1';
    mockInvoke.mockRejectedValueOnce(new Error('Invalid or expired pairing code'));
    await pairing.pairManual('192.168.1.9', null, ports, '000000');
    expect(pairing.error).toContain('Invalid or expired pairing code');
    expect(pairing.busy).toBe(false);
  });

  it('dispose() prevents late rescan or pairManual completions from mutating state or firing onPaired', async () => {
    let resolvePair: (() => void) | undefined;
    mockInvoke.mockImplementation(
      () => new Promise<void>((resolve) => { resolvePair = resolve; }),
    );
    const onPaired = vi.fn();
    const pairing = usePairing(onPaired);
    const ports = { ollama: 11435, whisper: 8081, pairing: 11436, lmstudio: null, omlx: null, vocab: null };

    const p = pairing.pairManual('192.168.1.9', null, ports, '123456');
    await vi.waitFor(() => expect(mockInvoke).toHaveBeenCalledTimes(1));

    pairing.dispose();
    resolvePair?.();
    await p;

    expect(onPaired).not.toHaveBeenCalled();
  });
});
