import { formatError } from '../types/errors';

export type ConnectionTestStatus = 'idle' | 'testing' | 'success' | 'error';

/**
 * The `'idle' | 'testing' | 'success' | 'error'` state machine behind every
 * "Test Connection" button (provider server sections in Settings → Models,
 * the remote-STT section, onboarding's provider step). The caller supplies
 * the test itself; this composable owns the status/message transitions,
 * the formatError mapping, and a re-entrancy guard while a test is in
 * flight.
 *
 * A result belongs to the operation that produced it. `reset()` — called
 * when the underlying config changes — and any newer `run()` retire the
 * operations that came before: one still in flight then settles without
 * publishing, so it can neither overwrite a newer result nor clear it.
 * `run()` resolves to whether ITS result is the one on show.
 *
 * Returns getters (`status`, `message`) so consumers stay reactive.
 */
export function useTestConnection() {
  let status = $state<ConnectionTestStatus>('idle');
  let message = $state('');

  /** The operation the status belongs to. Bumped by `reset()` and by every
   *  `run()` that starts. */
  let owner = 0;

  /** Run a test that resolves to a success message, or `null` when the
   *  caller discarded the run as superseded. Re-entrant calls while testing
   *  are ignored. Resolves to `true` when this run's result is the one on
   *  show. */
  async function run(test: () => Promise<string | null>): Promise<boolean> {
    if (status === 'testing') return false;
    const mine = ++owner;
    status = 'testing';
    message = '';
    try {
      const result = await test();
      if (mine !== owner) return false;
      if (result === null) {
        status = 'idle';
        message = '';
        return false;
      }
      message = result;
      status = 'success';
    } catch (e) {
      if (mine !== owner) return false;
      message = formatError(e) || 'Connection failed';
      status = 'error';
    }
    return true;
  }

  /** Clear the result — call when the underlying config (host/port)
   * changes so a stale ✓/✗ doesn't outlive the edit. A test still in flight
   * no longer owns the status: its answer is dropped when it arrives. */
  function reset(): void {
    owner += 1;
    status = 'idle';
    message = '';
  }

  return {
    get status() {
      return status;
    },
    get message() {
      return message;
    },
    run,
    reset,
  };
}
