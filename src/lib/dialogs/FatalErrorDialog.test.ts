// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen } from '@testing-library/svelte';
import FatalErrorDialog from './FatalErrorDialog.svelte';

const mockInvoke = vi.fn();

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => mockInvoke(...(args as [])),
}));

afterEach(() => {
  cleanup();
  mockInvoke.mockReset();
});

describe('FatalErrorDialog', () => {
  it('invokes crash-safe restart_app_from_recovery and quit_app_from_recovery', async () => {
    mockInvoke.mockResolvedValue(undefined);
    render(FatalErrorDialog, { props: { message: 'corrupt schema' } });

    await fireEvent.click(screen.getByRole('button', { name: /restart/i }));
    expect(mockInvoke).toHaveBeenCalledWith('restart_app_from_recovery');

    cleanup();
    mockInvoke.mockClear();
    render(FatalErrorDialog, { props: { message: 'corrupt schema' } });
    await fireEvent.click(screen.getByRole('button', { name: /quit/i }));
    expect(mockInvoke).toHaveBeenCalledWith('quit_app_from_recovery');
  });
});
