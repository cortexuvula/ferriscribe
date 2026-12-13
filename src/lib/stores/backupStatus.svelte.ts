import { getBackupStatus, type BackupStatus } from '../api/backup';
import { formatError } from '../types/errors';

const REFRESH_INTERVAL_MS = 5 * 60_000;
const FOCUS_DEBOUNCE_MS = 30_000;

class BackupStatusStore {
  status = $state<BackupStatus | null>(null);
  error = $state<string | null>(null);
  loading = $state(false);
  /** Session-only dismissal of the global BackupHealthBanner. Cleared if the
   *  health state changes to a different problem. */
  bannerDismissedCode = $state<string | null>(null);

  private seq = 0;
  private intervalHandle: ReturnType<typeof setInterval> | null = null;
  private focusHandler: (() => void) | null = null;
  private lastRefreshAt = 0;
  private active = false;

  async refresh(): Promise<BackupStatus | null> {
    const mySeq = ++this.seq;
    this.loading = true;
    this.lastRefreshAt = Date.now();
    try {
      const next = await getBackupStatus();
      if (mySeq !== this.seq) return null;
      this.status = next;
      this.error = null;
      return next;
    } catch (e) {
      if (mySeq !== this.seq) return null;
      // Stage07 honesty: a failed refresh drops the previously cached card so
      // an unknown state can never stay green.
      this.status = null;
      this.error = formatError(e) || 'Could not read backup status';
      return null;
    } finally {
      if (mySeq === this.seq) {
        this.loading = false;
      }
    }
  }

  start(): void {
    if (this.active) return;
    this.active = true;
    void this.refresh();
    this.intervalHandle = setInterval(() => {
      void this.refresh();
    }, REFRESH_INTERVAL_MS);
    if (typeof window !== 'undefined') {
      this.focusHandler = () => {
        if (Date.now() - this.lastRefreshAt >= FOCUS_DEBOUNCE_MS) {
          void this.refresh();
        }
      };
      window.addEventListener('focus', this.focusHandler);
    }
  }

  stop(): void {
    this.active = false;
    // Invalidate any in-flight refresh.
    this.seq++;
    this.loading = false;
    if (this.intervalHandle) {
      clearInterval(this.intervalHandle);
      this.intervalHandle = null;
    }
    if (this.focusHandler && typeof window !== 'undefined') {
      window.removeEventListener('focus', this.focusHandler);
      this.focusHandler = null;
    }
  }

  dismissBannerFor(healthCode: string): void {
    this.bannerDismissedCode = healthCode;
  }

  reset(): void {
    this.stop();
    this.status = null;
    this.error = null;
    this.bannerDismissedCode = null;
    this.lastRefreshAt = 0;
  }
}

export const backupStatusStore = new BackupStatusStore();
