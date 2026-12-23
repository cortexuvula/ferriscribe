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

class EndpointOfflineStoreClass {
  state = $state<OpenState | null>(null);

  /** Opens the dialog with `payload`; resolves when the user picks an
   *  action (retry / cancel / opened_settings). If `openAndWait` is
   *  called while another dialog is pending, the prior promise resolves
   *  with the new decision — matches the "modal at most one" rule. */
  openAndWait(
    payload: EndpointOfflinePayload,
    options?: EndpointOfflineDialogOptions,
  ): Promise<EndpointOfflineDecision> {
    return new Promise((resolve) => {
      const priorResolve = this.state?.resolve;
      this.state = {
        payload,
        recordingSaved: options?.recordingSaved ?? true,
        resolve: (decision) => {
          priorResolve?.(decision);
          resolve(decision);
        },
      };
    });
  }

  /** Internal: dialog component calls this when the user picks an action. */
  _resolve(decision: EndpointOfflineDecision): void {
    const s = this.state;
    if (s) {
      this.state = null;
      s.resolve(decision);
    }
  }

  /** Imperative close without resolving — used in teardown / tests. */
  close(): void {
    this.state = null;
  }
}

export const endpointOfflineStore = new EndpointOfflineStoreClass();
export type EndpointOfflineStore = typeof endpointOfflineStore;
