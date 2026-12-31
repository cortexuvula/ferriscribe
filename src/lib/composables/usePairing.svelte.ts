import { invoke } from '@tauri-apps/api/core';
import { suggestedClientLabel } from '../api/sharing';
import { settings } from '../stores/settings.svelte';
import { remoteAi } from '../stores/remoteAi.svelte';
import { formatError } from '../types/errors';

/** Shape of the `discover_servers` / `discover_via_tailscale` return values. */
export type Discovered = {
  instance_name: string;
  host: string;
  /// Addresses learned via mDNS broadcast (LAN multicast).
  addresses: string[];
  /// Addresses learned via Tailscale peer enumeration. Optional for
  /// serde backward-compat with older clients that didn't emit this field.
  tailscale_addresses?: string[];
  ports: {
    ollama: number | null;
    whisper: number | null;
    lmstudio: number | null;
    omlx: number | null;
    pairing: number | null;
    vocab: number | null;
  };
  version: string;
  /// Optional pinned TLS leaf certificate fingerprint (`sha256:<64-hex>`).
  tls_fingerprint?: string | null;
};

export type PairPorts = {
  ollama: number;
  whisper: number;
  pairing: number;
  lmstudio: number | null;
  omlx: number | null;
  vocab: number | null;
};

export type PairedConnection = {
  lan: string | null;
  tailscale: string | null;
  ports: PairPorts;
  label: string;
  tls_fingerprint?: string | null;
};

const TLS_FINGERPRINT_RE = /^sha256:[0-9a-f]{64}$/i;

/**
 * Validate and normalize an optional `sha256:<64-hex>` TLS fingerprint.
 * Returns `null` when absent, normalized lowercase string when valid, or
 * `'invalid'` when present but malformed.
 */
export function normalizeTlsFingerprint(
  raw: string | null | undefined,
): string | null | 'invalid' {
  if (raw === null || raw === undefined) return null;
  const trimmed = raw.trim();
  if (!trimmed) return 'invalid';
  if (!TLS_FINGERPRINT_RE.test(trimmed)) return 'invalid';
  return trimmed.toLowerCase();
}

/**
 * Format a `sha256:<64-hex>` fingerprint into a short human-verifiable
 * confirmation snippet (first 16 hex chars grouped as `XXXX:XXXX:XXXX:XXXX`).
 */
export function formatShortFingerprint(fp: string | null | undefined): string | null {
  const norm = normalizeTlsFingerprint(fp);
  if (!norm || norm === 'invalid') return null;
  const hex = norm.slice('sha256:'.length, 'sha256:'.length + 16).toUpperCase();
  return `${hex.slice(0, 4)}:${hex.slice(4, 8)}:${hex.slice(8, 12)}:${hex.slice(12, 16)}`;
}

/** Strip the mDNS suffix `._ferriscribe._tcp.local.` to recover the
 * human-readable friendly name the office-server admin set in the wizard. */
export function friendlyName(d: Discovered): string {
  const m = d.instance_name.match(/^(.+?)\._ferriscribe\._tcp\.local\.?$/);
  if (m) return m[1];
  return d.host || d.instance_name;
}

/**
 * Pick the most useful address from a set of resolved addresses:
 *   1. RFC1918 IPv4 (192.168/10/172.16-31) — almost always the right answer
 *      on a clinic LAN
 *   2. Other IPv4 (e.g. 100.x Tailscale CGNAT, public-routable)
 *   3. IPv6 ULA (fc/fd) or globally-routable
 *   4. IPv6 link-local (fe80::, last resort — usually unreachable across hosts)
 */
export function bestFrom(addresses: string[]): string | null {
  if (addresses.length === 0) return null;
  const score = (a: string): number => {
    const isV6 = a.includes(':');
    if (!isV6) {
      if (/^(192\.168\.|10\.|172\.(1[6-9]|2[0-9]|3[01])\.)/.test(a)) return 0;
      return 1;
    }
    if (/^fe80:/i.test(a)) return 3;
    return 2;
  };
  return [...addresses].sort((a, b) => score(a) - score(b))[0];
}

/**
 * Strict u16 port parser (`1..65535`). Rejects empty strings, trailing
 * garbage (`"11435abc"`), decimals, negatives, zero, and values > 65535.
 */
function parseStrictPort(raw: string | null): number | null {
  if (raw === null) return null;
  const trimmed = raw.trim();
  if (!/^\d+$/.test(trimmed)) return null;
  const v = Number(trimmed);
  return Number.isInteger(v) && v >= 1 && v <= 65535 ? v : null;
}

/**
 * mDNS browsers fire one ServiceResolved event per interface, so the same
 * logical office server appears N times with overlapping address sets.
 * Dedupe by instance_name (unique per service registration) and merge
 * addresses across events so the picker has every candidate.
 *
 * The same logical office server can also surface via both mDNS and the
 * Tailscale peer probe — when that happens we merge the LAN addresses
 * (`addresses`) and the tailnet addresses (`tailscale_addresses`) into a
 * single entry, keeping each channel's set separate so the slot routing in
 * `pairDiscovered` is correct.
 */
function dedupeDiscovered(discovered: Discovered[]): Discovered[] {
  // eslint-disable-next-line svelte/prefer-svelte-reactivity -- transient dedup map, not reactive state
  const seen = new Map<string, Discovered>();
  for (const d of discovered) {
    const ex = seen.get(d.instance_name);
    if (!ex) {
      seen.set(d.instance_name, {
        ...d,
        addresses: [...d.addresses],
        tailscale_addresses: [...(d.tailscale_addresses ?? [])],
      });
    } else {
      for (const a of d.addresses) if (!ex.addresses.includes(a)) ex.addresses.push(a);
      const tsList = (ex.tailscale_addresses ??= []);
      for (const a of d.tailscale_addresses ?? []) if (!tsList.includes(a)) tsList.push(a);
      if (!ex.tls_fingerprint && d.tls_fingerprint) {
        ex.tls_fingerprint = d.tls_fingerprint;
      }
    }
  }
  return Array.from(seen.values());
}

/**
 * Shared client-side pairing state machine for the settings panel
 * (ClientPair.svelte) and the onboarding wizard (StepPair.svelte).
 *
 * Svelte 5 runes in a `.svelte.ts` module keep the reactivity; callers reach
 * reactive values through the returned getters/setters and should call
 * `dispose()` from `onDestroy` to fence in-flight scans and pairing RPCs.
 *
 * `onPaired` runs after a successful pair (the settings panel reloads its
 * paired-connection display; the wizard loads and shows the capability
 * summary).
 */
export function usePairing(onPaired?: () => void | Promise<void>) {
  // `discovered` MUST be $state — rescan() reassigns it and the deduped
  // $derived tracks it. A plain `let` made the discovered-server list
  // permanently empty (the dedup only ran once at mount).
  let discovered = $state<Discovered[]>([]);
  let scanning = $state(false);
  let scanError = $state<string | null>(null);
  let pasteUrl = $state('');
  let label = $state('');
  let busy = $state(false);
  let error = $state<string | null>(null);
  let pendingDiscovered = $state<Discovered | null>(null);
  let pinCode = $state('');

  let disposed = false;
  let scanSeq = 0;

  const deduped = $derived.by(() => dedupeDiscovered(discovered));

  function dispose() {
    disposed = true;
  }

  /** Pre-fill the label from the OS hostname so the office server always
   * sees a meaningful computer name. Failure is non-fatal — the user can
   * still type a label manually. */
  async function prefillLabel() {
    if (label || disposed) return;
    try {
      const suggested = await suggestedClientLabel();
      if (!disposed && !label) label = suggested;
    } catch {
      // ignore — leave the input empty for the user to fill
    }
  }

  async function rescan() {
    if (disposed) return;
    const seq = ++scanSeq;
    scanning = true;
    scanError = null;
    discovered = [];
    try {
      // Run mDNS (LAN broadcast) and Tailscale-peer probes in parallel.
      // mDNS sees servers on the same physical network; Tailscale probing
      // sees servers reachable via the tailnet overlay. Either is valid;
      // the dedupe step (by instance_name) merges them into one entry per
      // logical office server when both paths succeed.
      const [lanRes, tsRes] = await Promise.allSettled([
        invoke<Discovered[]>('discover_servers', { timeoutMs: 3000 }),
        invoke<Discovered[]>('discover_via_tailscale', { timeoutMs: 3000 }),
      ]);
      if (disposed || seq !== scanSeq) return;

      const found: Discovered[] = [];
      const errors: string[] = [];

      if (lanRes.status === 'fulfilled') {
        found.push(...lanRes.value);
      } else {
        errors.push(`LAN discovery failed: ${formatError(lanRes.reason)}`);
      }
      if (tsRes.status === 'fulfilled') {
        found.push(...tsRes.value);
      } else {
        errors.push(`Tailscale discovery failed: ${formatError(tsRes.reason)}`);
      }

      discovered = found;
      if (errors.length > 0) {
        scanError = errors.join(' ');
      }
    } finally {
      if (!disposed && seq === scanSeq) {
        scanning = false;
      }
    }
  }

  async function pairManual(
    lan: string | null,
    tailscale: string | null,
    ports: PairPorts,
    code: string,
    tlsFingerprint?: string | null,
  ) {
    if (busy || disposed) return;
    busy = true;
    error = null;
    try {
      let tokenLabel = label.trim();
      if (!tokenLabel) {
        try {
          tokenLabel = (await suggestedClientLabel()).trim();
        } catch {
          tokenLabel = '';
        }
      }
      if (disposed) return;
      if (!tokenLabel) {
        error = 'Please enter a label for this computer.';
        return;
      }
      const args: Record<string, unknown> = {
        lan,
        tailscale,
        ports,
        code,
        label: tokenLabel,
      };
      if (tlsFingerprint) {
        args.tlsFingerprint = tlsFingerprint;
      }
      await invoke('pair_with_server', args);
      if (disposed) return;
      await settings.load();
      if (disposed) return;
      await remoteAi.refresh();
      if (disposed) return;
      pendingDiscovered = null;
      pinCode = '';
      await onPaired?.();
    } catch (e) {
      if (!disposed) {
        error = formatError(e);
      }
    } finally {
      if (!disposed) {
        busy = false;
      }
    }
  }

  function pairFromUrl() {
    if (busy || disposed) return;
    const trimmed = pasteUrl.trim();
    if (!trimmed.startsWith('ferriscribe://pair?')) {
      error = 'Not a FerriScribe pairing URL.';
      return;
    }
    let u: URL;
    try {
      // eslint-disable-next-line svelte/prefer-svelte-reactivity -- transient parse of the paste box, not reactive state
      u = new URL(trimmed.replace('ferriscribe://', 'http://x/'));
    } catch {
      error = 'Invalid FerriScribe pairing URL.';
      return;
    }

    const code = (u.searchParams.get('code') ?? '').trim();
    if (!code) {
      error = 'Pairing URL is missing a pairing code.';
      return;
    }

    const pp = parseStrictPort(u.searchParams.get('pp'));
    if (pp === null) {
      error = 'Pairing URL is missing a valid pairing port (pp).';
      return;
    }

    const op = parseStrictPort(u.searchParams.get('op'));
    const wp = parseStrictPort(u.searchParams.get('wp'));
    if (op === null || wp === null) {
      error = `Pairing URL has an out-of-range port (${op === null ? 'op' : 'wp'}).`;
      return;
    }

    // Optional ports: present-but-invalid is an error (a truncated or
    // hand-mangled URL), absent stays null. NaN/0/negative/>65535 all
    // reject — ports outside the u16 range can never be dialed.
    const optionalPort = (raw: string | null): number | null | 'invalid' => {
      if (raw === null) return null;
      const v = parseStrictPort(raw);
      return v === null ? ('invalid' as const) : v;
    };
    const lp = optionalPort(u.searchParams.get('lp'));
    const mp = optionalPort(u.searchParams.get('mp'));
    const vp = optionalPort(u.searchParams.get('vp'));
    if (lp === 'invalid' || mp === 'invalid' || vp === 'invalid') {
      error = 'Pairing URL has an out-of-range optional port (lp/mp/vp).';
      return;
    }

    // Empty `lan=` or `ts=` is not an address — normalize to null so it
    // can't reach the pair handshake as an empty-string host.
    const lanRaw = u.searchParams.get('lan')?.trim() ?? '';
    const tsRaw = u.searchParams.get('ts')?.trim() ?? '';
    const lan = lanRaw ? lanRaw : null;
    const ts = tsRaw ? tsRaw : null;
    if (!lan && !ts) {
      error = 'No reachable address in URL.';
      return;
    }

    let tf: string | null = null;
    if (u.searchParams.has('tf')) {
      const parsedTf = normalizeTlsFingerprint(u.searchParams.get('tf'));
      if (!parsedTf || parsedTf === 'invalid') {
        error = 'Pairing URL has an invalid TLS fingerprint (tf).';
        return;
      }
      tf = parsedTf;
    }

    return pairManual(
      lan,
      ts,
      {
        ollama: op,
        whisper: wp,
        pairing: pp,
        lmstudio: lp,
        omlx: mp,
        vocab: vp,
      },
      code,
      tf,
    );
  }

  function startDiscoveredPin(d: Discovered) {
    if (busy || disposed) return;
    const lan = bestFrom(d.addresses);
    const tailscale = (d.tailscale_addresses ?? [])[0] ?? null;
    if (!lan && !tailscale) {
      error = 'No reachable address for this server.';
      return;
    }
    error = null;
    pendingDiscovered = d;
    pinCode = '';
  }

  function cancelDiscoveredPin() {
    if (busy) return;
    pendingDiscovered = null;
    pinCode = '';
    error = null;
  }

  function submitDiscoveredPin() {
    if (busy || disposed || !pendingDiscovered) return;
    const code = pinCode.trim();
    if (!code) {
      error = 'Please enter the 6-digit code from the office server.';
      return;
    }
    return pairDiscovered(pendingDiscovered, code);
  }

  function pairDiscovered(d: Discovered, code?: string) {
    if (busy || disposed) return;
    // Route discovery-channel addresses into their semantically correct
    // RemoteEndpoint slots: mDNS-learned addresses go to `lan`,
    // Tailscale-learned addresses (e.g. MagicDNS hostnames like
    // `mac.tail161478.ts.net`) go to `tailscale`. `pair_with_server`
    // already handles all three combinations (lan-only, ts-only, both).
    const lan = bestFrom(d.addresses);
    const tailscale = (d.tailscale_addresses ?? [])[0] ?? null;
    if (!lan && !tailscale) {
      error = 'No reachable address for this server.';
      return;
    }
    if (code === undefined) {
      startDiscoveredPin(d);
      return;
    }
    const trimmedCode = code.trim();
    if (!trimmedCode) {
      error = 'Please enter the 6-digit code from the office server.';
      return;
    }
    const ports: PairPorts = {
      ollama: d.ports.ollama ?? 11435,
      whisper: d.ports.whisper ?? 8081,
      pairing: d.ports.pairing ?? 11436,
      lmstudio: d.ports.lmstudio ?? null,
      omlx: d.ports.omlx ?? null,
      vocab: d.ports.vocab ?? null,
    };
    const parsedTf = normalizeTlsFingerprint(d.tls_fingerprint);
    if (parsedTf === 'invalid') {
      error = 'Discovered server advertised an invalid TLS fingerprint.';
      return;
    }
    return pairManual(lan, tailscale, ports, trimmedCode, parsedTf);
  }

  return {
    get discovered() {
      return discovered;
    },
    get deduped() {
      return deduped;
    },
    get scanning() {
      return scanning;
    },
    get scanError() {
      return scanError;
    },
    get busy() {
      return busy;
    },
    get error() {
      return error;
    },
    set error(v: string | null) {
      error = v;
    },
    get label() {
      return label;
    },
    set label(v: string) {
      label = v;
    },
    get pasteUrl() {
      return pasteUrl;
    },
    set pasteUrl(v: string) {
      pasteUrl = v;
    },
    get pendingDiscovered() {
      return pendingDiscovered;
    },
    get pinCode() {
      return pinCode;
    },
    set pinCode(v: string) {
      pinCode = v;
    },
    dispose,
    prefillLabel,
    rescan,
    pairManual,
    pairFromUrl,
    startDiscoveredPin,
    cancelDiscoveredPin,
    submitDiscoveredPin,
    pairDiscovered,
  };
}
