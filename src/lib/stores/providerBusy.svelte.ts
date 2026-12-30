export type BusyKind = 'busy_retry' | 'slow_start' | 'header_timeout';

interface ProviderBusyEntry {
  provider: string;
  kind: BusyKind;
  count: number;
  dismissed: boolean;
}

/** PHI-free hints for this app session only; never persisted or synced. */
class ProviderBusyStore {
  entries = $state<ProviderBusyEntry[]>([]);

  recordBusy(provider: string, kind: BusyKind) {
    const key = provider.trim().toLowerCase();
    if (!key) return;
    const entry = this.entries.find((entry) => entry.provider === key);
    if (entry) {
      entry.kind = kind;
      entry.count++;
    } else {
      this.entries.push({ provider: key, kind, count: 1, dismissed: false });
    }
  }

  hasHint(provider: string): boolean {
    const key = provider.trim().toLowerCase();
    return this.entries.some((entry) => entry.provider === key && entry.count > 0 && !entry.dismissed);
  }

  dismiss(provider: string) {
    const key = provider.trim().toLowerCase();
    const entry = this.entries.find((entry) => entry.provider === key);
    if (entry) entry.dismissed = true;
  }

  reset() {
    this.entries = [];
  }
}

export const providerBusy = new ProviderBusyStore();
