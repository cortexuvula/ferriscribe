import {
  getRemoteAiCapabilities,
  pairedConnection,
  type AiProviderId,
  type RemoteAiCapabilities,
} from '../api/sharing';
import { settings } from './settings.svelte';
import type { AppConfig } from '../types';

export type RemoteOcrMode = '' | 'paired' | 'custom' | 'local';
export type EffectiveOcrProvider = '' | AiProviderId | 'custom';

export interface RemoteAiSnapshot {
  usesPairedServer: boolean;
  serverLabel: string;
  pairedProviders: Record<AiProviderId, boolean>;
  effectiveModel: string;
  ocrMode: RemoteOcrMode;
  effectiveOcrProvider: EffectiveOcrProvider;
  effectiveOcrModel: string;
}

const EMPTY_PAIRED_PROVIDERS: Record<AiProviderId, boolean> = {
  ollama: false,
  lmstudio: false,
  omlx: false,
};

function isAiProviderId(value: string): value is AiProviderId {
  return value === 'ollama' || value === 'lmstudio' || value === 'omlx';
}

function isLoopbackHost(host: string | undefined): boolean {
  if (!host) return true;
  const h = host.trim().toLowerCase().replace(/^\[/, '').replace(/\]$/, '');
  if (!h || h === 'localhost' || h === '::1') return true;
  return /^127\.\d{1,3}\.\d{1,3}\.\d{1,3}$/.test(h);
}

function activeHostForProvider(
  config: Pick<AppConfig, 'ai_provider' | 'ollama_host' | 'lmstudio_host' | 'omlx_host'>,
): string {
  switch (config.ai_provider) {
    case 'ollama':
      return config.ollama_host;
    case 'omlx':
      return config.omlx_host;
    default:
      return config.lmstudio_host;
  }
}

/**
 * Derive an atomic `RemoteAiSnapshot` from a `RemoteAiCapabilities` response
 * and the committed `AppConfig`. Runtime truth (Topology A): OCR runs against
 * `config.ai_provider` using `config.ocr_model ?? config.ai_model`.
 */
export function buildRemoteAiSnapshot(
  capabilities: RemoteAiCapabilities,
  config: Pick<
    AppConfig,
    'ai_provider' | 'ai_model' | 'ocr_model' | 'ollama_host' | 'lmstudio_host' | 'omlx_host'
  >,
  fallbackServerLabel = '',
): RemoteAiSnapshot {
  const usesPairedServer =
    capabilities.uses_paired_server === true && capabilities.active_uses_paired_server !== false;

  const pairedProviders: Record<AiProviderId, boolean> = { ...EMPTY_PAIRED_PROVIDERS };
  const providers = Array.isArray(capabilities?.providers) ? capabilities.providers : [];
  for (const provider of providers) {
    if (isAiProviderId(provider.id) && provider.owned_by_pairing) {
      pairedProviders[provider.id] = true;
    }
  }

  const activeProvider: AiProviderId | '' = isAiProviderId(config.ai_provider)
    ? config.ai_provider
    : '';
  const effectiveOcrModel = config.ocr_model || config.ai_model || '';

  if (usesPairedServer) {
    return {
      usesPairedServer: true,
      serverLabel: capabilities.server_label || fallbackServerLabel || '',
      pairedProviders,
      effectiveModel: config.ai_model || capabilities.default_model || '',
      ocrMode: 'paired',
      effectiveOcrProvider: activeProvider || capabilities.ocr?.provider || '',
      effectiveOcrModel,
    };
  }

  const loopback = isLoopbackHost(activeHostForProvider(config));
  return {
    usesPairedServer: false,
    serverLabel: '',
    pairedProviders,
    effectiveModel: config.ai_model || '',
    ocrMode: loopback ? 'local' : 'custom',
    effectiveOcrProvider: loopback ? activeProvider : 'custom',
    effectiveOcrModel,
  };
}

/**
 * Persistent reactive store for paired AI/OCR discovery state.
 *
 * Unlike `remoteStt` (which clears on Settings unmount), `remoteAi` persists
 * across Settings close because `StatusBar`, `EndpointHealthPill`, and
 * `ScreenshotOcrSection` mount outside Settings → AI Models.
 */
class RemoteAiStore {
  usesPairedServer = $state(false);
  serverLabel = $state('');
  pairedProviders = $state<Record<AiProviderId, boolean>>({ ...EMPTY_PAIRED_PROVIDERS });
  effectiveModel = $state('');
  ocrMode = $state<RemoteOcrMode>('');
  effectiveOcrProvider = $state<EffectiveOcrProvider>('');
  effectiveOcrModel = $state('');

  /** Monotonic epoch fence: any `publish()` or `reset()` invalidates an
   *  older in-flight `refresh()` so stale background results never clobber
   *  authoritative Settings observations or an unpair reset. */
  private epoch = 0;

  /** Atomically publish an authoritative snapshot (called by `AiRemoteSection`
   *  and `refresh()`). */
  publish(snapshot: RemoteAiSnapshot): void {
    this.epoch += 1;
    this.usesPairedServer = snapshot.usesPairedServer;
    this.serverLabel = snapshot.serverLabel;
    this.pairedProviders = { ...snapshot.pairedProviders };
    this.effectiveModel = snapshot.effectiveModel;
    this.ocrMode = snapshot.ocrMode;
    this.effectiveOcrProvider = snapshot.effectiveOcrProvider;
    this.effectiveOcrModel = snapshot.effectiveOcrModel;
  }

  /** Clear all paired AI/OCR state (called on unpair). */
  reset(): void {
    this.epoch += 1;
    this.usesPairedServer = false;
    this.serverLabel = '';
    this.pairedProviders = { ...EMPTY_PAIRED_PROVIDERS };
    this.effectiveModel = '';
    this.ocrMode = '';
    this.effectiveOcrProvider = '';
    this.effectiveOcrModel = '';
  }

  /** Lightweight background refresh (called on pair, StatusBar paired
   *  transitions, etc.). Silently ignores network/IPC errors so transient
   *  outages don't crash callers. */
  async refresh(): Promise<void> {
    const mine = ++this.epoch;
    try {
      const capabilities = await getRemoteAiCapabilities();
      let fallbackLabel = '';
      if (capabilities.uses_paired_server && !capabilities.server_label) {
        const conn = await pairedConnection().catch(() => null);
        fallbackLabel = conn?.label ?? '';
      }
      if (mine !== this.epoch) return;
      const cfg = settings.committedState ?? settings.state;
      const snapshot = buildRemoteAiSnapshot(capabilities, cfg, fallbackLabel);
      this.usesPairedServer = snapshot.usesPairedServer;
      this.serverLabel = snapshot.serverLabel;
      this.pairedProviders = { ...snapshot.pairedProviders };
      this.effectiveModel = snapshot.effectiveModel;
      this.ocrMode = snapshot.ocrMode;
      this.effectiveOcrProvider = snapshot.effectiveOcrProvider;
      this.effectiveOcrModel = snapshot.effectiveOcrModel;
    } catch {
      // Transient background discovery failure — leave existing state intact.
    }
  }
}

export const remoteAi = new RemoteAiStore();
