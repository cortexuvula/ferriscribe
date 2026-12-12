// @vitest-environment jsdom
import { cleanup, render, screen, fireEvent, waitFor } from '@testing-library/svelte';
import { afterEach, describe, expect, it, vi } from 'vitest';

const mockInvoke = vi.fn();

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args),
}));

import StepHostServer from './StepHostServer.svelte';

describe('StepHostServer.svelte', () => {
  afterEach(() => {
    cleanup();
    mockInvoke.mockReset();
  });

  it('starts sharing via ServerWizard, enables Next, and supports Back/Skip', async () => {
    mockInvoke.mockResolvedValue(undefined);
    const onNext = vi.fn();
    const onBack = vi.fn();
    const onSkip = vi.fn();

    render(StepHostServer, { onNext, onBack, onSkip });

    const nextBtn = screen.getByRole('button', { name: /Next/i }) as HTMLButtonElement;
    expect(nextBtn.disabled).toBe(true);

    await fireEvent.click(screen.getByRole('button', { name: /Back/i }));
    expect(onBack).toHaveBeenCalledOnce();

    await fireEvent.click(screen.getByRole('button', { name: /Skip for now/i }));
    expect(onSkip).toHaveBeenCalledOnce();

    await fireEvent.click(screen.getByRole('button', { name: /Start sharing/i }));
    await waitFor(() => expect(screen.getByRole('status').textContent).toContain('Office Server is running'));
    expect(mockInvoke).toHaveBeenCalledWith('start_sharing', { friendlyName: 'Clinic Server' });
    expect(nextBtn.disabled).toBe(false);

    await fireEvent.click(nextBtn);
    expect(onNext).toHaveBeenCalledOnce();
  });
});
