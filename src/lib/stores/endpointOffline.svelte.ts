import type {
  EndpointOfflineDecision,
  EndpointOfflinePayload,
} from '../api/invokeWithOfflineHandling';

export interface EndpointOfflineDialogOptions {
  /** Whether the interrupted action belongs to a persisted recording (default
   *  `true` for backwards compatibility with recording/pipeline callers).
   *  Set `false` for ephemeral actions like Translate-tab utterances so the
   *  dialog never claims "Your recording is saved." */
  recordingSaved?: boolean;
}

interface OpenState {
  payload: EndpointOfflinePayload;
  recordingSaved: boolean;
  resolve: (decision: EndpointOfflineDecision) => void;
}

interface OfflineWaiter {
  token: symbol;
  payload: EndpointOfflinePayload;
  recordingSaved: boolean;
  resolve: (decision: EndpointOfflineDecision) => void;
}

class EndpointOfflineStoreClass {
  state = $state<OpenState | null>(null);
  private waiters: OfflineWaiter[] = [];

  private _syncState(): void {
    const top = this.waiters[this.waiters.length - 1];
    if (!top) {
      this.state = null;
      return;
    }
    this.state = {
      payload: top.payload,
      recordingSaved: top.recordingSaved,
      resolve: (decision) => this._resolve(decision),
    };
  }

  /** Opens the dialog with `payload` and returns both the waiter token (for
   *  targeted cancellation via `cancelWaiter`) and the decision promise. */
  openAndWaitWithToken(
    payload: EndpointOfflinePayload,
    options?: EndpointOfflineDialogOptions,
  ): { token: symbol; promise: Promise<EndpointOfflineDecision> } {
    const token = Symbol('offline-waiter');
    const promise = new Promise<EndpointOfflineDecision>((resolve) => {
      this.waiters.push({
        token,
        payload,
        recordingSaved: options?.recordingSaved ?? true,
        resolve,
      });
      this._syncState();
    });
    return { token, promise };
  }

  /** Opens the dialog with `payload`; resolves when the user picks an
   *  action (retry / cancel / opened_settings). If `openAndWait` is
   *  called while another dialog is pending, all pending waiters resolve
   *  with the user's decision — matches the "modal at most one" rule. */
  openAndWait(
    payload: EndpointOfflinePayload,
    options?: EndpointOfflineDialogOptions,
  ): Promise<EndpointOfflineDecision> {
    return this.openAndWaitWithToken(payload, options).promise;
  }

  /** Remove only the specified waiter (e.g. when its `AbortSignal` fires),
   *  restoring any remaining waiter's dialog or closing if none remain. */
  cancelWaiter(token: symbol): void {
    const idx = this.waiters.findIndex((w) => w.token === token);
    if (idx === -1) return;
    this.waiters.splice(idx, 1);
    this._syncState();
  }

  /** Internal: dialog component calls this when the user picks an action. */
  _resolve(decision: EndpointOfflineDecision): void {
    if (this.waiters.length === 0) {
      this.state = null;
      return;
    }
    const pending = this.waiters.splice(0);
    this.state = null;
    for (const waiter of pending) {
      waiter.resolve(decision);
    }
  }

  /** Imperative close without resolving — used in teardown / tests. */
  close(): void {
    this.waiters = [];
    this.state = null;
  }
}

export const endpointOfflineStore = new EndpointOfflineStoreClass();
export type EndpointOfflineStore = typeof endpointOfflineStore;
