import { invoke } from '@tauri-apps/api/core';

export async function renameClient(id: number, label: string): Promise<void> {
  await invoke('rename_client', { id, label });
}

export async function suggestedClientLabel(): Promise<string> {
  return await invoke<string>('suggested_client_label');
}

/** Connection metadata for a paired office server (mirrors the Rust
 * `PairedConnection`); null when this machine isn't paired. */
export interface PairedConnectionInfo {
  lan: string | null;
  tailscale: string | null;
  ports: {
    ollama: number;
    whisper: number;
    pairing: number;
    lmstudio: number | null;
    omlx: number | null;
    vocab: number | null;
  };
  label: string;
}

/**
 * True when this machine is paired with an office server — providers route
 * through the office's proxies rather than local servers, which changes
 * what "provider offline" means for the user.
 */
export async function isPairedWithServer(): Promise<boolean> {
  const conn = await invoke<PairedConnectionInfo | null>('paired_endpoint');
  return conn !== null;
}

/** The saved pairing, or null when this machine is not paired. */
export async function pairedConnection(): Promise<PairedConnectionInfo | null> {
  return await invoke<PairedConnectionInfo | null>('paired_endpoint');
}

/** One STT engine an office server can transcribe with. Mirrors the Rust
 *  `SttEngineCapability` (crates/sharing/src/auth_proxy.rs). */
export interface RemoteSttEngine {
  id: 'whisper' | 'cohere';
  label: string;
  model: string;
  /** Installed on the server, so a client may select it. */
  available: boolean;
  /** The office machine's own engine — what a request with no preference gets. */
  active: boolean;
  /** Its server process is currently up. */
  running: boolean;
}

/** Engines of the paired office server. Mirrors the Rust
 *  `RemoteSttCapabilities` (src-tauri/src/commands/sharing/mod.rs). */
export interface RemoteSttCapabilities {
  /** False when the remote STT host/port/key are a custom override (or this
   *  machine is not paired): nothing was fetched from the paired server. */
  uses_paired_server: boolean;
  /** The server predates engine choice: it serves exactly one engine. */
  legacy_server: boolean;
  active_engine: string;
  engines: RemoteSttEngine[];
}

/** Which STT engines the paired office server has installed. Uses only the
 *  pairing's own endpoint and stored bearer. */
export async function getRemoteSttCapabilities(): Promise<RemoteSttCapabilities> {
  return await invoke<RemoteSttCapabilities>('get_remote_stt_capabilities');
}
