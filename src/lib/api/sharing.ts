import { invoke } from '@tauri-apps/api/core';
import type { AppConfig } from '../types';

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

/** Closed set of local/paired AI providers supported by the app. */
export type AiProviderId = 'ollama' | 'lmstudio' | 'omlx';

/** One model served by a paired office server AI provider. Mirrors the Rust
 *  `AiModelCapability` (crates/sharing/src/ai_capabilities.rs). */
export interface RemoteAiModelCapability {
  id: string;
  name: string;
  model_type?: string | null;
  clinical: boolean;
  ocr: boolean;
}

/** Status and models of one AI provider on the paired office server. Mirrors
 *  the Rust `RemoteAiProviderStatus` (src-tauri/src/commands/sharing/mod.rs). */
export interface RemoteAiProviderStatus {
  id: AiProviderId;
  label: string;
  proxy_port?: number | null;
  available: boolean;
  active: boolean;
  running: boolean;
  owned_by_pairing: boolean;
  adoptable_from_pairing: boolean;
  models: RemoteAiModelCapability[];
}

/** OCR capability metadata reported by the paired office server. Mirrors the
 *  Rust `OcrCapabilities` (crates/sharing/src/ai_capabilities.rs). */
export interface RemoteOcrCapabilities {
  available: boolean;
  provider?: AiProviderId | null;
  default_model?: string | null;
  configured_on_server: boolean;
}

/** Atomic paired LLM + OCR + Translation capability snapshot from the paired
 *  office server. Mirrors `RemoteAiCapabilities` in Rust. */
export interface RemoteAiCapabilities {
  paired: boolean;
  active_uses_paired_server: boolean;
  uses_paired_server: boolean;
  legacy_server: boolean;
  server_label: string;
  active_provider: AiProviderId | '';
  default_model: string;
  default_translation_model?: string | null;
  providers: RemoteAiProviderStatus[];
  ocr: RemoteOcrCapabilities;
}

/** Which AI providers, models, and OCR defaults the paired office server
 *  offers. Makes zero network calls when unpaired or when the active AI
 *  provider is custom-overridden. */
export async function getRemoteAiCapabilities(): Promise<RemoteAiCapabilities> {
  return await invoke<RemoteAiCapabilities>('get_remote_ai_capabilities');
}

/** Atomically switch to a paired office-server AI provider (including a
 *  late-arriving provider whose proxy booted after initial pairing) without
 *  dropping pairing ownership. Returns the updated persisted `AppConfig`. */
export async function usePairedAiProvider(
  provider: AiProviderId,
  model?: string | null,
  ocrModel?: string | null,
  translationModel?: string | null,
): Promise<AppConfig> {
  return await invoke<AppConfig>('use_paired_ai_provider', {
    provider,
    model: model ?? null,
    ...(ocrModel === undefined ? {} : { ocrModel }),
    ...(translationModel === undefined ? {} : { translationModel }),
  });
}
